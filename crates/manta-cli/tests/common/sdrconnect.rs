use num_complex::Complex32;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::Message;

pub struct FakeSdrconnect {
    pub port: u16,
    pub commands: Arc<Mutex<Vec<(String, String, String)>>>,
    // Read only by the restart test, which is Unix-only (it stops the daemon
    // with SIGINT); a Windows `-D warnings` build would reject them as unread.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub iq_enabled_at: Arc<Mutex<Vec<Instant>>>,
    #[cfg_attr(not(unix), allow(dead_code))]
    pub closed_at: Arc<Mutex<Option<Instant>>>,
    lna_change_requested: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}
impl FakeSdrconnect {
    pub fn start() -> Self {
        Self::start_stream(96_000, None)
    }

    pub fn start_stream(rate: u32, samples: Option<Vec<Complex32>>) -> Self {
        Self::start_mode(rate, samples, false, false)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn start_restarting() -> Self {
        Self::start_mode(96_000, None, true, false)
    }

    pub fn start_with_lna_change() -> Self {
        Self::start_mode(
            96_000,
            Some(vec![Complex32::default(); 960_000]),
            false,
            true,
        )
    }

    pub fn request_lna_change(&self) {
        self.lna_change_requested.store(true, Ordering::Release);
    }

    fn start_mode(
        rate: u32,
        samples: Option<Vec<Complex32>>,
        restart: bool,
        change_lna: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let seen = commands.clone();
        let iq_enabled_at = Arc::new(Mutex::new(Vec::new()));
        let iq_times = iq_enabled_at.clone();
        let closed_at = Arc::new(Mutex::new(None));
        let close_time = closed_at.clone();
        let lna_change_requested = Arc::new(AtomicBool::new(false));
        let change_requested = lna_change_requested.clone();
        let join = std::thread::spawn(move || {
            for session in 0..=usize::from(restart) {
                if session == 1 {
                    listener.set_nonblocking(true).unwrap();
                    let until = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < until {
                        if let Ok((tcp, _)) = listener.accept() {
                            drop(tcp);
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    listener.set_nonblocking(false).unwrap();
                }
                let (tcp, _) = listener.accept().unwrap();
                tcp.set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let mut ws = tungstenite::accept(tcp).unwrap();
                let mut props = std::collections::HashMap::from([
                    ("api_version".to_string(), "1.0.4".to_string()),
                    ("can_control".to_string(), "true".to_string()),
                    ("started".to_string(), "true".to_string()),
                    ("device_sample_rate".to_string(), rate.to_string()),
                    (
                        "device_center_frequency".to_string(),
                        "14074000".to_string(),
                    ),
                    ("lna_state".to_string(), "2".to_string()),
                    ("lna_state_min".to_string(), "0".to_string()),
                    ("lna_state_max".to_string(), "9".to_string()),
                ]);
                let started = Instant::now();
                while started.elapsed() < Duration::from_secs(5) {
                    let message = match ws.read() {
                        Ok(m) => m,
                        Err(_) => break,
                    };
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    let event = v["event_type"].as_str().unwrap_or("");
                    let key = v["property"].as_str().unwrap_or("");
                    let value = v["value"].as_str().unwrap_or("");
                    seen.lock()
                        .unwrap()
                        .push((event.into(), key.into(), value.into()));
                    match event {
                        "get_property" => {
                            if let Some(value) = props.get(key) {
                                let response = serde_json::json!({"event_type":"get_property_response","property":key,"value":value});
                                let _ = ws.send(Message::Text(response.to_string().into()));
                            }
                        }
                        "set_property" => {
                            props.insert(key.into(), value.into());
                            let response = serde_json::json!({"event_type":"property_changed","property":key,"value":value});
                            let _ = ws.send(Message::Text(response.to_string().into()));
                        }
                        "iq_stream_enable" => {
                            iq_times.lock().unwrap().push(Instant::now());
                            let paced_from = Instant::now();
                            if let Some(samples) = samples.as_ref() {
                                let mut changed_lna = false;
                                let mut sent = 0usize;
                                for chunk in samples.chunks(4096) {
                                    let mut frame = vec![2, 0];
                                    for sample in chunk {
                                        for component in [sample.re, sample.im] {
                                            let value = (component * 32768.0)
                                                .round()
                                                .clamp(-32768.0, 32767.0)
                                                as i16;
                                            frame.extend_from_slice(&value.to_le_bytes());
                                        }
                                    }
                                    if ws.send(Message::Binary(frame.into())).is_err() {
                                        break;
                                    }
                                    if change_lna
                                        && !changed_lna
                                        && change_requested.load(Ordering::Acquire)
                                    {
                                        let changed = serde_json::json!({"event_type":"property_changed","property":"lna_state","value":"6"});
                                        let _ = ws.send(Message::Text(changed.to_string().into()));
                                        changed_lna = true;
                                    }
                                    // Twice the declared rate on average.
                                    sent += chunk.len();
                                    sleep_until(
                                        paced_from
                                            + Duration::from_secs_f64(
                                                sent as f64 / rate as f64 / 2.0,
                                            ),
                                    );
                                }
                            } else {
                                let mut frame = vec![2, 0];
                                for _ in 0..4096 {
                                    frame.extend([0, 0, 0, 0]);
                                }
                                for frames in 1..=if restart {
                                    if session == 0 {
                                        25
                                    } else {
                                        240
                                    }
                                } else {
                                    30
                                } {
                                    if ws.send(Message::Binary(frame.clone().into())).is_err() {
                                        break;
                                    }
                                    sleep_until(paced_from + Duration::from_millis(42) * frames);
                                }
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                if restart && session == 0 {
                    *close_time.lock().unwrap() = Some(Instant::now());
                }
            }
        });
        Self {
            port,
            commands,
            iq_enabled_at,
            closed_at,
            lna_change_requested,
            join: Some(join),
        }
    }
}
/// Paces a stream against one absolute schedule, as the ka9q and KiwiSDR
/// fakes do. A sleep after each frame let every overshoot add up: on
/// `macos-latest` a frame meant to take 16 ms took about 95 ms, so a
/// 125 kS/s stream arrived at about 43 kS/s and W1AW never came. Here a late
/// frame is followed by the next ones without sleeping.
fn sleep_until(due: Instant) {
    let now = Instant::now();
    if due > now {
        std::thread::sleep(due - now);
    }
}

impl Drop for FakeSdrconnect {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
