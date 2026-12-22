use super::*;
use std::net::TcpListener;
use std::sync::mpsc;

#[test]
fn websocket_url_brackets_an_ipv6_address() {
    assert_eq!(websocket_url("::1", 5454), "ws://[::1]:5454/");
    assert_eq!(websocket_url("localhost", 5454), "ws://localhost:5454/");
}

fn fake(
    rate: u32,
    lna: u32,
    started: bool,
) -> (
    u16,
    mpsc::Receiver<Vec<wire::Envelope>>,
    std::thread::JoinHandle<()>,
) {
    fake_with_push(rate, lna, started, None)
}
fn fake_with_push(
    rate: u32,
    lna: u32,
    started: bool,
    push: Option<(&'static str, &'static str)>,
) -> (
    u16,
    mpsc::Receiver<Vec<wire::Envelope>>,
    std::thread::JoinHandle<()>,
) {
    fake_with_modes(rate, lna, started, push, true, false, false)
}
fn fake_with_modes(
    rate: u32,
    lna: u32,
    started: bool,
    push: Option<(&'static str, &'static str)>,
    control: bool,
    auth: bool,
    oversized: bool,
) -> (
    u16,
    mpsc::Receiver<Vec<wire::Envelope>>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        if auth {
            let request = serde_json::json!({"event_type":"auth_request","property":"","value":""});
            ws.send(Message::Text(request.to_string().into())).unwrap();
        }
        let mut props = HashMap::from([
            ("api_version".to_string(), "1.0.4".to_string()),
            ("can_control".to_string(), control.to_string()),
            ("started".to_string(), started.to_string()),
            ("device_sample_rate".to_string(), rate.to_string()),
            (
                "device_center_frequency".to_string(),
                "14074000".to_string(),
            ),
            ("lna_state".to_string(), lna.to_string()),
            ("lna_state_min".to_string(), "0".to_string()),
            ("lna_state_max".to_string(), "9".to_string()),
        ]);
        let mut commands = Vec::new();
        while let Ok(message) = ws.read() {
            let Message::Text(text) = message else {
                continue;
            };
            let env = wire::parse_text(&text).unwrap();
            commands.push(env.clone());
            match env.event_type.as_str() {
                "get_property" => {
                    if let Some(value) = props.get(&env.property) {
                        let reply = serde_json::json!({"event_type":"get_property_response","property":env.property,"value":value});
                        if ws.send(Message::Text(reply.to_string().into())).is_err() {
                            return;
                        }
                    }
                }
                "set_property" => {
                    props.insert(env.property.clone(), env.value.clone());
                    let reply = serde_json::json!({"event_type":"property_changed","property":env.property,"value":env.value});
                    if ws.send(Message::Text(reply.to_string().into())).is_err() {
                        return;
                    }
                }
                "device_stream_enable" => {
                    props.insert("started".into(), "true".into());
                    let reply = serde_json::json!({"event_type":"property_changed","property":"started","value":"true"});
                    if ws.send(Message::Text(reply.to_string().into())).is_err() {
                        return;
                    }
                }
                "iq_stream_enable" => {
                    let _ = tx.send(commands);
                    let mut bytes = vec![2, 0];
                    for _ in 0..16_384 {
                        bytes.extend([0, 0x40, 0, 0xc0]);
                    }
                    if ws.send(Message::Binary(bytes.into())).is_err() {
                        return;
                    }
                    if oversized {
                        let mut huge = vec![2, 0];
                        huge.resize(8 * 1024 * 1024 + 4096, 0);
                        if ws.send(Message::Binary(huge.into())).is_err() {
                            return;
                        }
                    }
                    if let Some((property, value)) = push {
                        let changed = serde_json::json!({"event_type":"property_changed","property":property,"value":value});
                        if ws.send(Message::Text(changed.to_string().into())).is_err() {
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    return;
                }
                _ => {}
            }
        }
        let _ = tx.send(commands);
    });
    (port, rx, handle)
}
fn config(port: u16, lna: Option<u32>) -> SdrconnectConfig {
    let mut cfg = SdrconnectConfig::new("127.0.0.1", 7_030_000);
    cfg.port = port;
    cfg.lna_state = lna;
    cfg
}
fn faulty_handshake(fault: &'static str) -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        while let Ok(Message::Text(text)) = ws.read() {
            let env = wire::parse_text(&text).unwrap();
            let value = match env.property.as_str() {
                "can_control" => "true",
                "started" => "true",
                "device_sample_rate" if fault == "no_rate" => continue,
                "device_sample_rate" => "96000",
                "device_center_frequency" => "14074000",
                _ => continue,
            };
            let reply = serde_json::json!({
                "event_type": "get_property_response",
                "property": env.property,
                "value": value,
            });
            if ws.send(Message::Text(reply.to_string().into())).is_err() {
                break;
            }
        }
    });
    (port, handle)
}
#[test]
fn connect_tunes_then_enables_iq_last() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let mut source = SdrconnectIqSource::connect(config(port, Some(4))).unwrap();
    let commands = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let tune = commands
        .iter()
        .position(|e| e.event_type == "set_property" && e.property == "device_center_frequency")
        .unwrap();
    let lna = commands
        .iter()
        .position(|e| e.event_type == "set_property" && e.property == "lna_state")
        .unwrap();
    let iq = commands
        .iter()
        .position(|e| e.event_type == "iq_stream_enable")
        .unwrap();
    assert!(tune < lna && lna < iq);
    assert_eq!(source.center_freq_hz(), 7_030_000.0);
    assert_eq!(source.sample_rate(), 96_000.0);
    let mut out = vec![Complex32::default(); 128];
    assert_eq!(source.read(&mut out).unwrap(), 128);
    assert_eq!(out[0], Complex32::new(0.5, -0.5));
    handle.join().unwrap();
}
#[test]
fn a_stopped_device_is_started_before_iq_is_enabled() {
    let (port, rx, handle) = fake(96_000, 2, false);
    let _src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    let commands = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        commands
            .iter()
            .position(|e| e.event_type == "device_stream_enable")
            .unwrap()
            < commands
                .iter()
                .position(|e| e.event_type == "iq_stream_enable")
                .unwrap()
    );
    handle.join().unwrap();
}
#[test]
fn resamples_a_rate_the_channelizer_cannot_take() {
    let (port, rx, handle) = fake(125_000, 2, true);
    let mut src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    assert_eq!(src.server_rate_hz(), 125_000);
    assert_eq!(src.sample_rate(), 96_000.0);
    assert_eq!(src.trusted_band_hz(), Some((-43_449.6, 43_449.6)));
    let mut out = vec![Complex32::default(); 128];
    assert_eq!(src.read(&mut out).unwrap(), 128);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}
#[test]
fn reports_the_servers_rate_when_the_channelizer_takes_it() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    assert_eq!(src.server_rate_hz(), 96_000);
    assert_eq!(src.sample_rate(), 96_000.0);
    assert_eq!(src.trusted_band_hz(), None);
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}
#[test]
fn lna_state_is_set_and_reported_on_the_settings_channel() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let (tx, report) = mpsc::sync_channel(8);
    let mut cfg = config(port, Some(4));
    cfg.settings_tx = Some(tx);
    let generation = cfg.settings_generation.clone();
    let src = SdrconnectIqSource::connect(cfg).unwrap();
    assert_eq!(src.lna_state(), Some(4));
    let (n, status) = report.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(n, generation.load(Ordering::SeqCst));
    assert_eq!(status.lna_state, Some(4));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}
#[test]
fn lna_state_outside_the_reported_range_is_refused() {
    let (port, rx, handle) = fake(96_000, 2, true);
    assert!(SdrconnectIqSource::connect(config(port, Some(12)))
        .err()
        .unwrap()
        .to_string()
        .contains("outside the range"));
    drop(rx);
    handle.join().unwrap();
}
#[test]
fn an_out_of_range_lna_state_names_the_tune_value_and_range() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let err = SdrconnectIqSource::connect(config(port, Some(12)))
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("lna_state 12"), "{err}");
    assert!(err.contains("at 7030000 Hz"), "{err}");
    assert!(err.contains(" to "), "{err}");
    drop(rx);
    handle.join().unwrap();
}
#[test]
fn an_unround_rate_with_no_small_ratio_is_refused() {
    assert!(output_rate(1_999_999)
        .unwrap_err()
        .to_string()
        .contains("no small ratio"));
}
#[test]
fn an_implausible_rate_is_refused() {
    assert!(output_rate(7_999).is_err());
    assert!(output_rate(20_000_001).is_err());
}

#[test]
fn a_retune_by_another_client_ends_the_read_with_an_error() {
    let (port, rx, handle) = fake_with_push(
        96_000,
        2,
        true,
        Some(("device_center_frequency", "14074000")),
    );
    let mut src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    let mut buf = vec![Complex32::default(); 20_000];
    assert!(src.read(&mut buf).unwrap() > 0);
    let err = src.read(&mut buf).unwrap_err();
    assert!(err.to_string().contains("retuned"));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}
#[test]
fn a_sample_rate_change_ends_the_read_with_an_error() {
    let (port, rx, handle) =
        fake_with_push(96_000, 2, true, Some(("device_sample_rate", "125000")));
    let mut src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    let mut buf = vec![Complex32::default(); 20_000];
    assert!(src.read(&mut buf).unwrap() > 0);
    let err = src.read(&mut buf).unwrap_err();
    assert!(err.to_string().contains("sample rate changed"));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}
#[test]
fn an_lna_state_change_by_another_client_is_reported_and_noticed() {
    let (port, rx, handle) = fake_with_push(96_000, 2, true, Some(("lna_state", "6")));
    let (tx, report) = mpsc::sync_channel(8);
    let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = notices.clone();
    let mut cfg = config(port, Some(4));
    cfg.settings_tx = Some(tx);
    let mut src = SdrconnectIqSource::connect(cfg)
        .unwrap()
        .with_notice(Box::new(move |notice| seen.lock().unwrap().push(notice)));
    let mut buf = vec![Complex32::default(); 20_000];
    src.read(&mut buf).unwrap();
    let _ = src.read(&mut buf);
    assert_eq!(src.lna_state(), Some(6));
    let _ = report.try_recv().unwrap();
    assert_eq!(report.try_recv().unwrap().1.lna_state, Some(6));
    assert!(matches!(
        &notices.lock().unwrap()[0],
        SdrconnectNotice::LnaStateChanged { reported: 6, .. }
    ));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}

#[test]
fn can_control_false_is_refused_naming_it() {
    let (port, rx, handle) = fake_with_modes(96_000, 2, true, None, false, false, false);
    let err = SdrconnectIqSource::connect(config(port, None))
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("can_control = false"), "{err}");
    drop(rx);
    handle.join().unwrap();
}
#[test]
fn an_auth_request_is_refused_naming_tls_and_authentication() {
    let (port, rx, handle) = fake_with_modes(96_000, 2, true, None, true, true, false);
    let err = SdrconnectIqSource::connect(config(port, None))
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("authentication"), "{err}");
    assert!(err.contains("TLS"), "{err}");
    drop(rx);
    handle.join().unwrap();
}
#[test]
fn a_centre_the_server_does_not_confirm_fails_within_the_handshake_budget() {
    let (port, handle) = faulty_handshake("wrong_center");
    let before = Instant::now();
    let err = SdrconnectIqSource::connect(config(port, None))
        .err()
        .unwrap()
        .to_string();
    assert!(before.elapsed() <= Duration::from_secs(12));
    assert!(
        err.contains("still reports device_center_frequency"),
        "{err}"
    );
    handle.join().unwrap();
}
#[test]
fn an_unanswered_sample_rate_request_fails_within_the_handshake_budget() {
    let (port, handle) = faulty_handshake("no_rate");
    let before = Instant::now();
    let err = SdrconnectIqSource::connect(config(port, None))
        .err()
        .unwrap()
        .to_string();
    assert!(before.elapsed() <= Duration::from_secs(12));
    assert!(
        err.contains("did not answer get_property device_sample_rate"),
        "{err}"
    );
    handle.join().unwrap();
}
#[test]
fn no_lna_state_configured_sends_no_set_and_reports_the_radios_value() {
    let (port, rx, handle) = fake(96_000, 3, true);
    let (tx, report) = mpsc::sync_channel(8);
    let mut cfg = config(port, None);
    cfg.settings_tx = Some(tx);
    let src = SdrconnectIqSource::connect(cfg).unwrap();
    assert_eq!(src.lna_state(), Some(3));
    let cmds = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(!cmds
        .iter()
        .any(|e| e.event_type == "set_property" && e.property == "lna_state"));
    assert_eq!(report.try_recv().unwrap().1.lna_state, Some(3));
    handle.join().unwrap();
}

#[test]
fn a_close_from_the_server_is_a_read_error() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let mut src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    let mut buf = vec![Complex32::default(); 20_000];
    assert!(src.read(&mut buf).unwrap() > 0);
    let err = src.read(&mut buf).unwrap_err();
    assert!(
        err.to_string().contains("WebSocket read") || err.to_string().contains("closed"),
        "{err}"
    );
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}
#[test]
fn a_silent_server_reports_a_stall_then_no_usable_samples() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let mut src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    src.stall = StallEpisode::new(Duration::from_millis(300));
    src.budget = UsableSampleBudget::new(Duration::from_millis(750));
    let mut buf = vec![Complex32::default(); 20_000];
    assert!(src.read(&mut buf).unwrap() > 0);
    assert_eq!(src.read(&mut buf).unwrap(), 0);
    assert!(src.take_stalled());
    let err = src.read(&mut buf).unwrap_err();
    assert!(crate::is_no_usable_samples(&err), "{err}");
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}

#[test]
fn a_message_larger_than_the_bound_is_rejected_not_buffered() {
    let (port, rx, handle) = fake_with_modes(96_000, 2, true, None, true, false, true);
    let mut src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    let mut buf = vec![Complex32::default(); 20_000];
    assert!(src.read(&mut buf).unwrap() > 0);
    let err = src.read(&mut buf).unwrap_err();
    assert!(
        err.chain().any(|cause| matches!(
            cause.downcast_ref::<tungstenite::Error>(),
            Some(tungstenite::Error::Capacity(_))
        )),
        "{err:?}"
    );
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    drop(src);
    handle.join().unwrap();
}

#[test]
fn slow_iq_raises_one_rate_notice() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = notices.clone();
    let mut src = SdrconnectIqSource::connect(config(port, None))
        .unwrap()
        .with_notice(Box::new(move |notice| seen.lock().unwrap().push(notice)));
    src.first_iq = Some(Instant::now() - Duration::from_secs(10));
    let mut buf = vec![Complex32::default(); 20_000];
    assert!(src.read(&mut buf).unwrap() > 0);
    let _ = src.read(&mut buf);
    let notices = notices.lock().unwrap();
    assert_eq!(notices.len(), 1);
    assert!(matches!(notices[0], SdrconnectNotice::SlowIq { .. }));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}

#[test]
fn iq_at_the_declared_rate_raises_no_notice() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = notices.clone();
    let mut src = SdrconnectIqSource::connect(config(port, None))
        .unwrap()
        .with_notice(Box::new(move |notice| seen.lock().unwrap().push(notice)));
    src.first_iq = Some(Instant::now() - Duration::from_secs(10));
    src.received_pairs = 960_000;
    let mut buf = vec![Complex32::default(); 20_000];
    assert!(src.read(&mut buf).unwrap() > 0);
    assert!(notices.lock().unwrap().is_empty());
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}

#[test]
fn acquisition_start_offset_is_measured_before_iq_enable() {
    let (port, rx, handle) = fake(96_000, 2, true);
    let before = Instant::now();
    let src = SdrconnectIqSource::connect(config(port, None)).unwrap();
    assert!(src.acquisition_start_offset() <= before.elapsed());
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
}

fn resample_fixture(input: &[Complex32], rate_in: usize, rate_out: usize) -> Vec<Complex32> {
    let mut r = Fft::<f32>::new(rate_in, rate_out, 16_384, 2, FixedSync::Input).unwrap();
    let mut trim = r.output_delay();
    let mut output = Vec::new();
    let mut at = 0;
    while at < input.len() {
        let need = r.input_frames_next();
        let mut raw = vec![0.0f32; need * 2];
        for (i, sample) in input[at..input.len().min(at + need)].iter().enumerate() {
            raw[2 * i] = sample.re;
            raw[2 * i + 1] = sample.im;
        }
        let frames = r.output_frames_next();
        let mut target = vec![0.0f32; frames * 2];
        let source = InterleavedSlice::new(&raw, 2, need).unwrap();
        let mut sink = InterleavedSlice::new_mut(&mut target, 2, frames).unwrap();
        let (_, produced) = r.process_into_buffer(&source, &mut sink, None).unwrap();
        for i in 0..produced {
            if trim > 0 {
                trim -= 1;
            } else {
                output.push(Complex32::new(target[2 * i], target[2 * i + 1]));
            }
        }
        at += need;
    }
    output
}
#[test]
fn resampler_delay_is_trimmed_so_sample_zero_is_input_sample_zero() {
    let mut input = vec![Complex32::default(); 125_000];
    input[25_000] = Complex32::new(1.0, 0.0);
    let output = resample_fixture(&input, 125_000, 96_000);
    let peak = output
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.norm_sqr().partial_cmp(&b.norm_sqr()).unwrap())
        .unwrap()
        .0;
    assert!(peak.abs_diff(19_200) <= 1, "peak at {peak}");
}
fn tone(rate: usize, freq: f32, count: usize) -> Vec<Complex32> {
    (0..count)
        .map(|n| Complex32::from_polar(0.5, std::f32::consts::TAU * freq * n as f32 / rate as f32))
        .collect()
}
fn level_at(samples: &[Complex32], rate: usize, freq: f32) -> f32 {
    let sum = samples
        .iter()
        .enumerate()
        .fold(Complex32::default(), |sum, (n, s)| {
            sum + *s
                * Complex32::from_polar(1.0, -std::f32::consts::TAU * freq * n as f32 / rate as f32)
        });
    sum.norm() / samples.len() as f32
}
#[test]
fn resampled_tone_keeps_its_frequency_and_level() {
    let input = tone(250_000, 10_000.0, 16_384 * 31);
    let output = resample_fixture(&input, 250_000, 192_000);
    let settled = &output[50_000..200_000];
    let at = level_at(settled, 192_000, 10_000.0);
    assert!((20.0 * (at / 0.5).log10()).abs() < 0.1, "level {at}");
    assert!((output.len() as f64 / (input.len() as f64 * 192.0 / 250.0) - 1.0).abs() < 0.001);
}
#[test]
fn resampled_passband_is_flat_to_the_trusted_edge() {
    let measure = |fraction: f32| {
        let frequency = fraction * 192_000.0;
        let input = tone(250_000, frequency, 500_000);
        let output = resample_fixture(&input, 250_000, 192_000);
        level_at(&output[50_000..200_000], 192_000, frequency)
    };
    let inner = measure(0.1);
    let edge = measure(0.4526);
    let stop = measure(0.52);
    assert!(
        20.0 * (edge / inner).log10() > -1.0,
        "inner={inner}, edge={edge}"
    );
    assert!(
        20.0 * (stop / inner).log10() < -100.0,
        "inner={inner}, stop={stop}"
    );
}

/// A server that reports `first_rate`, then pushes `pushed_rate` while it
/// confirms the tune, and after `iq_stream_enable` streams IQ with an
/// `lna_state` push between messages.
fn rate_push_and_lna_burst(
    first_rate: &'static str,
    pushed_rate: &'static str,
) -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let text = |event: &str, property: &str, value: &str| {
            Message::Text(
                serde_json::json!({"event_type":event,"property":property,"value":value})
                    .to_string()
                    .into(),
            )
        };
        let mut rate = first_rate;
        while let Ok(Message::Text(t)) = ws.read() {
            let env = wire::parse_text(&t).unwrap();
            let reply = match (env.event_type.as_str(), env.property.as_str()) {
                ("get_property", "can_control" | "started") => "true",
                ("get_property", "device_sample_rate") => rate,
                ("get_property", "lna_state") => "2",
                ("set_property", "device_center_frequency") => {
                    rate = pushed_rate;
                    if ws
                        .send(text("property_changed", "device_sample_rate", rate))
                        .is_err()
                    {
                        return;
                    }
                    let _ = ws.send(text("property_changed", &env.property, &env.value));
                    continue;
                }
                ("iq_stream_enable", _) => {
                    let mut iq = vec![2, 0];
                    for _ in 0..4_096 {
                        iq.extend([0, 0x40, 0, 0xc0]);
                    }
                    for message in [
                        Message::Binary(iq.clone().into()),
                        text("property_changed", "lna_state", "9"),
                        Message::Binary(iq.clone().into()),
                        Message::Binary(iq.into()),
                    ] {
                        if ws.send(message).is_err() {
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    return;
                }
                _ => continue,
            };
            if ws
                .send(text("get_property_response", &env.property, reply))
                .is_err()
            {
                return;
            }
        }
    });
    (port, handle)
}

#[test]
fn a_rate_pushed_during_the_handshake_replaces_the_rate_read_before_it() {
    let (port, handle) = rate_push_and_lna_burst("96000", "192000");
    let source = SdrconnectIqSource::connect(config(port, None)).unwrap();
    assert_eq!(source.server_rate_hz(), 192_000);
    assert_eq!(source.sample_rate(), 192_000.0);
    drop(source);
    handle.join().unwrap();
}

#[test]
fn a_resampled_source_reports_its_trusted_band_as_its_passband() {
    let (port, handle) = rate_push_and_lna_burst("125000", "125000");
    let source = SdrconnectIqSource::connect(config(port, None)).unwrap();
    let edge = 0.4526 * 96_000.0;
    assert_eq!(source.trusted_band_hz(), Some((-edge, edge)));
    assert_eq!(source.rf_passband_hz(), (-edge, edge));
    assert_eq!(source.device_sample_rate_hz(), Some(125_000.0));
    drop(source);
    handle.join().unwrap();
    let (port, handle) = rate_push_and_lna_burst("96000", "96000");
    let source = SdrconnectIqSource::connect(config(port, None)).unwrap();
    assert_eq!(source.rf_passband_hz(), (-48_000.0, 48_000.0));
    drop(source);
    handle.join().unwrap();
}

#[test]
fn an_lna_report_the_full_queue_refused_is_sent_on_a_later_read() {
    let (port, handle) = rate_push_and_lna_burst("96000", "96000");
    let (tx, rx) = mpsc::sync_channel(1);
    let mut cfg = config(port, None);
    cfg.settings_tx = Some(tx);
    let mut source = SdrconnectIqSource::connect(cfg).unwrap();
    let mut out = vec![Complex32::default(); 4_096];
    // The first IQ message, then the push of 9 while the queue still
    // holds the connect-time report of 2.
    assert_eq!(source.read(&mut out).unwrap(), 4_096);
    assert_eq!(source.read(&mut out).unwrap(), 4_096);
    assert_eq!(rx.try_recv().unwrap().1.lna_state, Some(2));
    assert!(rx.try_recv().is_err());
    assert_eq!(source.read(&mut out).unwrap(), 4_096);
    assert_eq!(rx.try_recv().unwrap().1.lna_state, Some(9));
    drop(source);
    handle.join().unwrap();
}

#[test]
fn connect_reads_destination_lna_range_after_tune() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let mut tuned = false;
        let mut commands = Vec::new();
        while let Ok(Message::Text(text)) = ws.read() {
            let env = wire::parse_text(&text).unwrap();
            commands.push((env.event_type.clone(), env.property.clone()));
            let (kind, value) = match (env.event_type.as_str(), env.property.as_str()) {
                ("get_property", "can_control") => ("get_property_response", "true".to_string()),
                ("get_property", "started") => ("get_property_response", "true".to_string()),
                ("get_property", "device_sample_rate") => {
                    ("get_property_response", "96000".to_string())
                }
                ("get_property", "lna_state_min") => ("get_property_response", "0".to_string()),
                ("get_property", "lna_state_max") => (
                    "get_property_response",
                    if tuned { "6" } else { "9" }.to_string(),
                ),
                ("set_property", "device_center_frequency") => {
                    tuned = true;
                    ("property_changed", env.value.clone())
                }
                ("set_property", "lna_state") => ("property_changed", env.value.clone()),
                ("iq_stream_enable", _) => break,
                _ => continue,
            };
            let reply =
                serde_json::json!({"event_type":kind,"property":env.property,"value":value});
            ws.send(Message::Text(reply.to_string().into())).unwrap();
        }
        commands
    });
    let error = SdrconnectIqSource::connect(config(port, Some(7)))
        .err()
        .unwrap();
    assert!(error.to_string().contains("0 to 6"), "{error:?}");
    let commands = server.join().unwrap();
    let tune = commands
        .iter()
        .position(|c| c.0 == "set_property" && c.1 == "device_center_frequency")
        .unwrap();
    let range = commands
        .iter()
        .position(|c| c.0 == "get_property" && c.1 == "lna_state_max")
        .unwrap();
    assert!(tune < range);
}

#[test]
fn connect_ignores_a_queued_lna_range_push_before_the_fresh_reply() {
    // The server pushes the previous band's minimum (1) before answering the
    // fresh post-tune request with the destination band's range (0 to 6).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let send =
            |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, kind: &str, p: &str, v: &str| {
                let reply = serde_json::json!({"event_type":kind,"property":p,"value":v});
                ws.send(Message::Text(reply.to_string().into())).unwrap();
            };
        while let Ok(Message::Text(text)) = ws.read() {
            let env = wire::parse_text(&text).unwrap();
            match (env.event_type.as_str(), env.property.as_str()) {
                ("get_property", "can_control" | "started") => {
                    send(&mut ws, "get_property_response", &env.property, "true")
                }
                ("get_property", "device_sample_rate") => {
                    send(&mut ws, "get_property_response", &env.property, "96000")
                }
                ("get_property", "lna_state_min") => {
                    send(&mut ws, "property_changed", "lna_state_min", "1");
                    send(&mut ws, "get_property_response", "lna_state_min", "0");
                }
                ("get_property", "lna_state_max") => {
                    send(&mut ws, "property_changed", "lna_state_max", "9");
                    send(&mut ws, "get_property_response", "lna_state_max", "6");
                }
                ("set_property", _) => send(&mut ws, "property_changed", &env.property, &env.value),
                ("iq_stream_enable", _) => return true,
                _ => {}
            }
        }
        false
    });
    let source = SdrconnectIqSource::connect(config(port, Some(0)));
    let source = source.expect("state 0 lies inside the fresh 0 to 6 range");
    assert_eq!(source.lna_range, Some((0, 6)));
    drop(source);
    assert!(server.join().unwrap());
}

#[test]
fn connect_reports_the_as_found_lna_state_from_the_fresh_reply() {
    // With no configured state, the server pushes the previous band's state
    // (4) before answering the post-tune request with the current one (2).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let send =
            |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, kind: &str, p: &str, v: &str| {
                let reply = serde_json::json!({"event_type":kind,"property":p,"value":v});
                ws.send(Message::Text(reply.to_string().into())).unwrap();
            };
        while let Ok(Message::Text(text)) = ws.read() {
            let env = wire::parse_text(&text).unwrap();
            match (env.event_type.as_str(), env.property.as_str()) {
                ("get_property", "can_control" | "started") => {
                    send(&mut ws, "get_property_response", &env.property, "true")
                }
                ("get_property", "device_sample_rate") => {
                    send(&mut ws, "get_property_response", &env.property, "96000")
                }
                ("get_property", "lna_state_min") => {
                    send(&mut ws, "get_property_response", "lna_state_min", "0")
                }
                ("get_property", "lna_state_max") => {
                    send(&mut ws, "get_property_response", "lna_state_max", "6")
                }
                ("get_property", "lna_state") => {
                    send(&mut ws, "property_changed", "lna_state", "4");
                    send(&mut ws, "get_property_response", "lna_state", "2");
                }
                ("set_property", _) => send(&mut ws, "property_changed", &env.property, &env.value),
                ("iq_stream_enable", _) => return true,
                _ => {}
            }
        }
        false
    });
    let source = SdrconnectIqSource::connect(config(port, None)).unwrap();
    assert_eq!(source.lna_state(), Some(2));
    drop(source);
    assert!(server.join().unwrap());
}
