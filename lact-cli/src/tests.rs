//! Exercise command dispatch over a private socket pair. No system daemon.
use super::*;
use lact_schema::args::clap::Parser;
use serde_json::{Value, json};
use std::{os::unix::net::UnixStream, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const ID: &str = "10DE:0001-10DE:0010-ffff:03:00.0";

fn devices() -> Value {
    json!([{"id":ID},{"id":"10DE:0001-10DE:0010-ffff:04:00.0"}])
}

fn config() -> Value {
    json!({
        "fan_control_enabled":false,
        "nvidia_power_cap_mode":"ioctl",
        "power_cap":230.0,
        "min_memory_clock":405,"max_memory_clock":810,
        "mem_clock_offsets":{"0":-2000},
        "clock_domain_offsets":{"1":450,"2":400},
        "xbar_ratio":77,
        "nvidia_rail_controls":{"nvvdd":{"max_voltage_uv":950000},"msvdd":{"ocp_limit_ma":65000}}
    })
}

async fn exchange(argv: &[&str], responses: Vec<(&str, Value)>) -> (Result<()>, Vec<Value>) {
    let args =
        CliArgs::try_parse_from(["cli", "--json"].into_iter().chain(argv.iter().copied())).unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    server.set_nonblocking(true).unwrap();
    let client = DaemonClient::from_stream(client, false).unwrap();
    let mut server = BufReader::new(tokio::net::UnixStream::from_std(server).unwrap());
    let dialogue = async {
        let mut requests = vec![];
        for (cmd, data) in responses {
            let mut line = String::new();
            server.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["command"], cmd);
            requests.push(request);
            let reply = json!({"status":"ok","data":data});
            server
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut unexpected = String::new();
        assert_eq!(
            server.read_line(&mut unexpected).await.unwrap(),
            0,
            "unexpected request {unexpected}"
        );
        requests
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(dispatch(&args, client), dialogue)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn set_merges_rails_ratio_and_power_mode_in_one_confirmation() {
    let mut expected = config();
    expected["xbar_ratio"] = json!(82);
    expected["nvidia_rail_controls"]["msvdd"]["ocp_limit_ma"] = json!(62_125);
    let (result, requests) = exchange(
        &[
            "-g",
            ID,
            "set",
            "--msvdd-ocp-a",
            "62.125",
            "--xbar-ratio",
            "82",
        ],
        vec![
            ("list_devices", devices()),
            ("get_gpu_config", config()),
            ("set_gpu_config", json!(15)),
            ("confirm_pending_config", Value::Null),
            ("get_gpu_config", expected.clone()),
        ],
    )
    .await;
    result.unwrap();
    assert_eq!(requests[2]["args"]["id"], ID);
    assert_eq!(requests[2]["args"]["config"], expected);
    assert_eq!(requests[3]["args"]["command"], "confirm");
}

#[tokio::test]
async fn preview_noop_and_multi_gpu_guard_never_send_settings() {
    for args in [
        vec!["set", "--dry-run", "--nvvdd-max-mv", "955"],
        vec!["set"],
        vec!["-g", "0", "set", "--xbar-ratio", "77"],
    ] {
        let (result, _) = exchange(
            &args,
            vec![("list_devices", devices()), ("get_gpu_config", config())],
        )
        .await;
        result.unwrap();
    }
    for args in [
        vec!["set", "--xbar-ratio", "82"],
        vec!["lock", "off"],
        vec!["curve", "--clear"],
        vec!["power-limit", "set", "220"],
    ] {
        let (result, _) = exchange(&args, vec![("list_devices", devices())]).await;
        assert!(result.unwrap_err().to_string().contains("--gpu-id"));
    }
}

#[tokio::test]
async fn lock_uses_the_daemon_and_keeps_the_vram_lock() {
    let (result, req) = exchange(
        &["lock", "2200", "--gpu-id", "0"],
        vec![
            ("list_devices", devices()),
            ("get_gpu_config", config()),
            ("set_gpu_config", json!(15)),
            ("confirm_pending_config", Value::Null),
        ],
    )
    .await;
    result.unwrap();
    let mut expected = config();
    expected["min_core_clock"] = json!(2200);
    expected["max_core_clock"] = json!(2200);
    assert_eq!(req[2]["args"]["config"], expected);
}

#[tokio::test]
async fn rail_status_with_deferred_intent_uses_only_lightweight_reads() {
    let info = json!({
        "driver":"nvidia", "link_info":{},
        "nvidia_runtime":{"protocol_version":1,"available":false,"managed":false,"rails_pending":true,
        "device":{"uuid":"GPU-test","bdf":"ffff:03:00.0"}, "rails":[]}
    });
    let (result, req) = exchange(
        &["-g", "0", "rails"],
        vec![
            ("list_devices", devices()),
            ("get_gpu_config", config()),
            ("device_info", info),
        ],
    )
    .await;
    result.unwrap();
    assert_eq!(req[2]["args"]["include_api_info"], false);
}

#[tokio::test]
async fn bench_reports_short_child_exit_using_only_the_private_test_socket() {
    let stats = serde_json::to_value(lact_schema::DeviceStats::default()).unwrap();
    for (program, success) in [("/usr/bin/true", true), ("/usr/bin/false", false)] {
        let (result, req) = exchange(
            &["-g", "0", "bench", "--", program],
            vec![("list_devices", devices()), ("device_stats", stats.clone())],
        )
        .await;
        assert_eq!(result.is_ok(), success, "{result:?}");
        assert_eq!(req[1]["args"]["id"], ID);
    }
}

#[tokio::test]
async fn invalid_settings_and_foreign_devices_fail_before_commit() {
    for args in [
        vec!["-g", "1", "set", "--nvvdd-max-mv", "900"],
        vec!["-g", "0", "set", "--nvvdd-min-mv", "1000"],
        vec!["-g", "0", "set", "--max-mem-clock", "10"],
    ] {
        let (result, _) = exchange(
            &args,
            vec![
                (
                    "list_devices",
                    json!([{"id":ID},{"id":"1002:0000-1002:0000-ffff:10:00.0"}]),
                ),
                ("get_gpu_config", config()),
            ],
        )
        .await;
        assert!(result.is_err());
    }
}
