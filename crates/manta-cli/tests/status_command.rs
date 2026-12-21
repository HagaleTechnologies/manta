//! MAN-285: an older CLI preserves additive fields from a newer daemon.

mod common;

use common::{fake_server, http_reply};
use manta_server::status_doc::{render_human, StatusDoc};
use serde_json::{json, Value};
use std::process::Output;
use std::time::Duration;

fn status_body(health: &str) -> Value {
    json!({
        "schema_version": 1,
        "version": "9.9.9-newer-daemon",
        "uptime_seconds": 123,
        "spots_total": 456,
        "telnet_clients": 1,
        "json_clients": 0,
        "ws_clients": 0,
        "active_tracks": 2,
        "foo": 1,
        "uplink": {
            "health": health,
            "connected_targets": 0,
            "enabled_targets": 0,
            "sent_total": 0,
            "suppressed_total": 0,
            "reconnects_total": 0,
            "reconnect_window_seconds": 300,
            "flapping_threshold": 3,
            "targets": [],
            "uplink_extra": "x"
        }
    })
}

fn status(body: &Value, json: bool) -> Output {
    let (addr, requests) = fake_server(http_reply("200 OK", &body.to_string()), 1);
    let mut cmd = common::manta();
    cmd.args(["status", "--addr", &addr.to_string()]);
    if json {
        cmd.arg("--json");
    }
    let output = cmd.output().unwrap();
    let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(request.starts_with("GET /status HTTP/1.1"), "{request:?}");
    output
}

#[test]
fn status_json_prints_a_field_this_build_does_not_know() {
    let body = status_body("down");
    let output = status(&body, true);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("\"foo\""), "{stdout}");
    let value: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["foo"], 1);
    assert_eq!(value["uplink"]["uplink_extra"], "x");
    assert_eq!(value, body);
}

#[test]
fn status_summary_is_unchanged_by_a_field_this_build_does_not_know() {
    let body = status_body("ok");
    let doc: StatusDoc = serde_json::from_value(body.clone()).unwrap();
    let output = status(&body, false);
    let mut without_extra = body;
    without_extra.as_object_mut().unwrap().remove("foo");
    without_extra["uplink"]
        .as_object_mut()
        .unwrap()
        .remove("uplink_extra");
    let baseline = status(&without_extra, false);
    for result in [&output, &baseline] {
        assert_eq!(result.status.code(), Some(0), "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
    }
    assert_eq!(output.stdout, baseline.stdout);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        render_human(&doc)
    );
}

#[test]
fn status_renders_protocol_1_lag_without_changing_exit_code() {
    let mut body = status_body("ok");
    body["sources"] = json!([{
        "name": "20m", "healthy": true, "losses_total": 0,
        "last_loss_reason": null, "last_loss_age_seconds": null,
        "falling_behind": true
    }]);
    let active = status(&body, false);
    assert_eq!(active.status.code(), Some(0), "{active:?}");
    let active_text = String::from_utf8(active.stdout).unwrap();
    assert!(active_text.contains("  20m"));
    assert!(active_text.contains("    Falling behind\n"));

    body["sources"][0]["falling_behind"] = json!(false);
    let recovered = status(&body, false);
    assert_eq!(recovered.status.code(), Some(0), "{recovered:?}");
    assert!(!String::from_utf8(recovered.stdout)
        .unwrap()
        .contains("Falling behind"));

    body["sources"][0]
        .as_object_mut()
        .unwrap()
        .remove("falling_behind");
    let old = status(&body, false);
    assert_eq!(old.status.code(), Some(0), "{old:?}");
    assert!(!String::from_utf8(old.stdout)
        .unwrap()
        .contains("Falling behind"));

    body["sources"][0]["falling_behind"] = json!(true);
    let json_output = status(&body, true);
    assert_eq!(json_output.status.code(), Some(0), "{json_output:?}");
    let value: Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_eq!(value["sources"][0]["falling_behind"], true);
}

/// MAN-541: the design's `rbn_compare` object, with the 20m warning held.
fn rbn_compare_body() -> Value {
    let band = |band: &str, hz: f64, n: u64, ppm: Value, err: Value, over: Value, warning: bool| {
        json!({"band": band, "median_offset_hz": hz, "samples": n, "median_ppm": ppm,
               "ppm_error": err, "over_limit_seconds": over, "warning": warning})
    };
    let reading = |band: &str, hz: f64, n: u64, ppm: Value, err: Value| {
        json!({"band": band, "median_offset_hz": hz, "samples": n, "median_ppm": ppm,
               "ppm_error": err})
    };
    json!({
        "window_seconds": 3600,
        "min_samples": 20,
        "skew_warn_ppm": 2.0,
        "skew_hold_seconds": 1800,
        "bands": [
            band("80m", 13.5, 41, json!(3.803), json!(2.2), Value::Null, false),
            band("40m", 21.0, 8, Value::Null, Value::Null, Value::Null, false),
            band("20m", 42.0, 40, json!(2.995), json!(0.564), json!(2100), true),
            band("15m", 63.0, 24, json!(2.996), json!(0.485), json!(720), false),
        ],
        "inputs": [{
            "entry": null,
            "names": ["kiwi"],
            "applied_ppm": 0.0,
            "replaced_by_flag": false,
            "bands": [
                reading("80m", 13.5, 41, json!(3.803), json!(2.2)),
                reading("40m", 21.0, 8, Value::Null, Value::Null),
                reading("20m", 42.0, 40, json!(2.995), json!(0.564)),
                reading("15m", 63.0, 24, json!(2.996), json!(0.485)),
            ],
            "observed_ppm": 3.017,
            "ppm_error": 0.363,
            "suggested_ppm": -3.02
        }]
    })
}

#[test]
fn status_prints_the_rbn_skew_block_from_a_daemon() {
    let mut body = status_body("ok");
    body["rbn_compare"] = rbn_compare_body();
    let output = status(&body, false);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("RBN skew, last hour"), "{stdout}");
    assert!(
        stdout.contains("  [input]                            0.00   -3.02  0.36\n"),
        "{stdout}"
    );
    assert!(stdout.contains("WARN for 35 min"), "{stdout}");
}

#[test]
fn status_exit_code_ignores_a_skew_warning() {
    let mut body = status_body("ok");
    body["rbn_compare"] = rbn_compare_body();
    let output = status(&body, false);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

fn level_body() -> Value {
    let mut body = status_body("ok");
    body["input_levels"] = json!([{
        "name":"lowbands", "available":true,
        "clipping":{"window_seconds":60,"full_scale_fraction":0.002,
            "warning":{"code":"clipping","message":"Clipping.","advice":"Add attenuation or lower gain."}},
        "bands":[{"band":"80m","noise_floor_dbfs":-92.4,"history_minutes":360,
            "range_db":0.4,"history_state":"complete",
            "warning":{"code":"receiver_noise_limited","message":"Receiver-noise-limited.",
                "advice":"Check the antenna, filters and preamp."}}],
        "settings":[
            {"name":"rf_gain","value":0.0,"unit":"dB","provenance":"reported"},
            {"name":"attenuator","value":6.0,"unit":"dB","provenance":"set"},
            {"name":"preamp","value":false,"unit":null,"provenance":"configured"},
            {"name":"rf_agc","value":true,"unit":null,"provenance":"reported"}]
    }]);
    body
}

#[test]
fn status_places_floor_warning_and_radio_settings_under_their_input() {
    let body = level_body();
    let output = status(&body, false);
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("lowbands\n    Full scale: 0.200%"), "{text}");
    assert!(
        text.contains("80m noise floor: -92.4 dBFS per channel"),
        "{text}"
    );
    assert!(
        text.contains("WARN: Receiver-noise-limited. Check the antenna, filters and preamp."),
        "{text}"
    );
    assert!(text.contains("RF gain: 0 dB (reported)"), "{text}");
    assert!(text.contains("Attenuator: 6 dB (set)"), "{text}");
    assert!(text.contains("Preamp: off (configured)"), "{text}");
    assert!(text.contains("RF AGC: on (reported)"), "{text}");
    assert_eq!(
        serde_json::from_slice::<Value>(&status(&body, true).stdout).unwrap(),
        body
    );
}

#[test]
fn status_accepts_schema_one_without_input_levels() {
    let body = status_body("ok");
    let text = String::from_utf8(status(&body, false).stdout).unwrap();
    assert!(!text.contains("Input levels:"));
}

#[test]
fn status_exit_code_ignores_input_level_warnings() {
    let output = status(&level_body(), false);
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn doctor_reads_live_floor_warnings_without_opening_a_receiver() {
    for json_output in [false, true] {
        let body = level_body();
        let (addr, requests) = fake_server(http_reply("200 OK", &body.to_string()), 1);
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("station.toml");
        std::fs::write(&config, format!("[server]\nstation_callsign = \"W1AW\"\nmetrics_bind_addr = \"127.0.0.1\"\nmetrics_port = {}\ntelnet_port = 0\njson_port = 0\n", addr.port())).unwrap();
        let mut cmd = common::manta();
        cmd.args(["doctor", "--config"]).arg(&config);
        if json_output {
            cmd.arg("--json");
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(request.starts_with("GET /status HTTP/1.1"));
        let text = String::from_utf8(output.stdout).unwrap();
        if json_output {
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["checksStatus"], "WARN");
            assert_eq!(value["checks"][0]["name"], "noise floor");
        } else {
            assert!(
                text.contains("WARN  noise floor: lowbands 80m: Receiver-noise-limited."),
                "{text}"
            );
            assert!(!text.contains("metrics port"));
            assert!(!text.contains("receiver:"));
        }
    }
}
