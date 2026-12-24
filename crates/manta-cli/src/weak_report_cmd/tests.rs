use super::*;
use manta_engine::funnel::{band_totals, SpawnVeto, TrackCloseReason, TrackFound};
use std::collections::BTreeMap;

fn parse(text: &str) -> Result<Vec<WeakStation>> {
    parse_key(text, "k.jsonl")
}

fn err(text: &str) -> String {
    parse(text).unwrap_err().to_string()
}

#[test]
fn key_lines_parse_the_documented_fields() {
    let key = concat!(
        r#"{"call":"w1aw","freq_hz":14012340,"start_s":0,"end_s":45,"wpm":20,"snr_db":20}"#,
        "\n\n   \n",
        r#"{"call":"N0XYZ","freq_hz":13972009.375,"start_s":8,"duration_s":14.5,"wpm":22.5,"snr_db":-1.5,"sends":"K1KBC"}"#,
        "\n",
    );
    let stations = parse(key).unwrap();
    assert_eq!(stations.len(), 2);
    let a = &stations[0];
    assert_eq!(a.call, "W1AW");
    assert_eq!(a.freq_hz, 14_012_340.0);
    assert_eq!(a.start_s, 0.0);
    assert_eq!(a.end_s, 45.0);
    assert!(!a.end_estimated);
    assert_eq!(a.wpm, 20.0);
    assert_eq!(a.snr_db, 20.0);
    let b = &stations[1];
    assert_eq!(b.call, "N0XYZ");
    assert_eq!(b.freq_hz, 13_972_009.375);
    assert_eq!(b.end_s, 22.5);
    assert!(!b.end_estimated);
    assert_eq!(b.wpm, 22.5);
    assert_eq!(b.snr_db, -1.5);
}

#[test]
fn key_errors_name_the_line_and_the_field() {
    let good = r#"{"call":"W1AW","freq_hz":14012340,"start_s":0,"end_s":45,"wpm":20,"snr_db":20}"#;
    let on_line_2 = |bad: &str| err(&format!("{good}\n{bad}\n"));
    let cases: &[(&str, &str)] = &[
        (
            r#"{"call":"W1AW","freq_hz":1,"end_s":45,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: missing field `start_s`",
        ),
        (
            r#"{"freq_hz":1,"start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: missing field `call`",
        ),
        (
            r#"{"call":"W1AW","start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: missing field `freq_hz`",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":0,"snr_db":20}"#,
            "k.jsonl:2: missing field `wpm`",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":0,"wpm":20}"#,
            "k.jsonl:2: missing field `snr_db`",
        ),
        (
            r#"{"call":7,"freq_hz":1,"start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `call` is not a string",
        ),
        (
            r#"{"call":"W1AW","freq_hz":"14012340","start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `freq_hz` is not a finite number",
        ),
        (
            r#"{"call":"W1AW","freq_hz":0,"start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `freq_hz` must be above 0",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":-1,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `start_s` must be at or above 0",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":0,"wpm":0,"snr_db":20}"#,
            "k.jsonl:2: field `wpm` must be above 0",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":0,"wpm":20,"snr_db":null}"#,
            "k.jsonl:2: field `snr_db` is not a finite number",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":5,"end_s":5,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `end_s` must be above `start_s`",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":5,"duration_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `duration_s` must be above 0",
        ),
        (
            r#"{"call":"W1AW","freq_hz":1,"start_s":0,"end_s":9,"duration_s":9,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: fields `end_s` and `duration_s` are both given; give one",
        ),
        (
            r#"{"call":"W1-AW","freq_hz":1,"start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `call` must be 1 to 12 characters from A-Z, 0-9 and /",
        ),
        (
            r#"{"call":"","freq_hz":1,"start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `call` must be 1 to 12 characters from A-Z, 0-9 and /",
        ),
        (
            r#"{"call":"ABCDEFGHIJKLM","freq_hz":1,"start_s":0,"wpm":20,"snr_db":20}"#,
            "k.jsonl:2: field `call` must be 1 to 12 characters from A-Z, 0-9 and /",
        ),
        (r#"["W1AW"]"#, "k.jsonl:2: not a JSON object"),
    ];
    for (bad, want) in cases {
        assert_eq!(on_line_2(bad), *want, "key line {bad}");
    }
    assert!(on_line_2("{not json").starts_with("k.jsonl:2: not valid JSON ("));
    assert_eq!(
        on_line_2(r#"{"call":"W1AW","freq_hz":1,"start_s":0,"wpm":1e-50,"snr_db":20}"#),
        "k.jsonl:2: field `wpm` gives no keyed length; give `end_s` or `duration_s`"
    );
    assert_eq!(
        on_line_2(
            r#"{"call":"W1AW","freq_hz":1,"start_s":1e308,"duration_s":1e308,"wpm":20,"snr_db":20}"#
        ),
        "k.jsonl:2: field `duration_s` must be a finite number above 0"
    );
    assert_eq!(
        err("\n\n"),
        "k.jsonl: no stations (one JSON object per line)"
    );
}

#[test]
fn a_missing_end_is_estimated_from_the_payload() {
    let s = &parse(r#"{"call":"AB2KLK","freq_hz":13964000,"start_s":8,"wpm":20,"snr_db":12}"#)
        .unwrap()[0];
    assert!(s.end_estimated);
    assert!(
        (s.end_s - 8.0 - 15.06).abs() < 0.01,
        "estimated end {} s",
        s.end_s
    );
    // Twice the speed, half the length.
    let fast = &parse(r#"{"call":"AB2KLK","freq_hz":13964000,"start_s":8,"wpm":40,"snr_db":12}"#)
        .unwrap()[0];
    assert!((fast.end_s - 8.0 - 7.53).abs() < 0.01, "{}", fast.end_s);
}

fn station(call: &str, freq_hz: f64, start_s: f64, end_s: f64, snr_db: f64) -> WeakStation {
    WeakStation {
        call: call.into(),
        freq_hz,
        start_s,
        end_s,
        end_estimated: false,
        wpm: 20.0,
        snr_db,
    }
}

fn blank_row(st: WeakStation) -> WeakRow {
    WeakRow {
        call_len: st.call.len(),
        station: st,
        outside_passband: false,
        births: 0,
        track: TrackFound::None,
        pre_existing_born_s: None,
        matched_on_decoder_freq: false,
        confirmed: None,
        decoder: None,
        chars_copied: None,
        lost_at: Some(WeakStep::TrackStart),
        nearest_birth_hz: None,
        refused: Vec::new(),
        closes: BTreeMap::new(),
        open_at_end: 0,
        best_text: None,
    }
}

fn copied_row(st: WeakStation) -> WeakRow {
    WeakRow {
        births: 1,
        track: TrackFound::Born,
        confirmed: Some(true),
        decoder: Some(true),
        chars_copied: Some(st.call.len()),
        lost_at: None,
        best_text: Some(format!("CQ DE {}", st.call)),
        ..blank_row(st)
    }
}

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn render_lays_out_the_header_rows_and_bands() {
    let mut est = station("AB2KLK", 13_964_000.0, 8.0, 23.06, 12.0);
    est.end_estimated = true;
    let rows = vec![
        copied_row(station("W1AW", 14_012_340.0, 0.0, 45.0, 20.0)),
        copied_row(est),
        blank_row(station("AC3AGO", 13_988_028.125, 12.0, 26.82, -1.5)),
    ];
    let (bands, all) = band_totals(&rows);
    let report = WeakReport {
        rows,
        bands,
        all,
        spots: Vec::new(),
    };
    let tol = WeakTolerances::default();
    let lines = render(&report, "weak.key.jsonl", SHA, &[], 0.0, &tol);
    assert_eq!(
        lines[0],
        format!("weak-signal report: 3 stations from weak.key.jsonl (sha256 {SHA})")
    );
    assert_eq!(
        lines[1],
        "weak-signal report: track within 50 Hz, born from 0.5 s before start to end or alive \
         then (pre-existing); characters to 3.0 s after end; frequency correction 0 ppm; SNR \
         bands of 3 dB on the key's snr_db"
    );
    assert_eq!(
        lines[2],
        "weak-signal report: the report's pass emitted 0 spots, identical to the decode's"
    );
    assert_eq!(lines[3], "");
    let tokens =
        |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_string).collect() };
    assert_eq!(
        tokens(&lines[4]),
        [
            "call",
            "freq_khz",
            "start_s",
            "end_s",
            "wpm",
            "snr_db",
            "births",
            "track",
            "confirmed",
            "decoder",
            "copied",
            "lost_at",
            "note"
        ]
    );
    assert_eq!(
        tokens(&lines[5]),
        [
            "W1AW",
            "14012.340",
            "0.0",
            "45.0",
            "20",
            "+20.0",
            "1",
            "born",
            "yes",
            "yes",
            "4/4",
            "-"
        ]
    );
    assert_eq!(
        tokens(&lines[6]),
        [
            "AB2KLK",
            "13964.000",
            "8.0",
            "23.1",
            "20",
            "+12.0",
            "1",
            "born",
            "yes",
            "yes",
            "6/6",
            "-",
            "end",
            "estimated"
        ]
    );
    assert_eq!(
        tokens(&lines[7]),
        [
            "AC3AGO",
            "13988.028",
            "12.0",
            "26.8",
            "20",
            "-1.5",
            "0",
            "no",
            "-",
            "-",
            "-",
            "track-start",
            "no",
            "birth",
            "within",
            "200",
            "Hz"
        ]
    );
    // Columns line up: every row's `track` cell starts where its header does.
    let at = lines[4].find("track").unwrap();
    assert_eq!(&lines[5][at..at + 4], "born");
    assert_eq!(&lines[7][at..at + 2], "no");
    assert!(lines.iter().all(|l| l == l.trim_end()));
    assert_eq!(lines[8], "");
    assert_eq!(
        tokens(&lines[9]),
        [
            "snr_band",
            "stations",
            "track",
            "decoder",
            "copied",
            "lost_track_start",
            "lost_decoder",
            "lost_copy",
            "pre_existing"
        ]
    );
    assert_eq!(
        tokens(&lines[10]),
        ["[-3,0)", "1", "0", "0", "0", "1", "0", "0", "0"]
    );
    assert_eq!(
        tokens(&lines[11]),
        ["[12,15)", "1", "1", "1", "1", "0", "0", "0", "0"]
    );
    assert_eq!(
        tokens(&lines[12]),
        ["[18,21)", "1", "1", "1", "1", "0", "0", "0", "0"]
    );
    assert_eq!(
        tokens(&lines[13]),
        ["all", "3", "2", "2", "2", "1", "0", "0", "0"]
    );
    assert_eq!(lines.len(), 14);
    // The key is named by file name and hash, never by a directory.
    let name = key_name(Path::new("/tmp/x/weak.key.jsonl"));
    assert_eq!(name, "weak.key.jsonl");
    let again = render(&report, &name, SHA, &[], 0.0, &tol);
    assert_eq!(again, lines);
    assert!(again.iter().all(|l| !l.contains("/tmp/x")));
}

#[test]
fn notes_follow_the_documented_grammar() {
    let tol = WeakTolerances::default();
    let st = || station("AC3AGO", 13_988_028.125, 12.0, 26.82, -12.0);
    let mut r = blank_row(st());
    assert_eq!(note(&r, &tol), "no birth within 200 Hz");
    r.nearest_birth_hz = Some(62.4);
    r.refused = vec![
        (SpawnVeto::OwnedByTrack, 3767),
        (SpawnVeto::CoolingDown, 1885),
    ];
    assert_eq!(
        note(&r, &tol),
        "nearest birth +62 Hz; refused ownedByTrack:3767 coolingDown:1885"
    );
    r.nearest_birth_hz = Some(-48.0);
    r.refused.clear();
    assert_eq!(note(&r, &tol), "nearest birth -48 Hz");
    r.outside_passband = true;
    assert_eq!(note(&r, &tol), "outside passband");

    let mut d = WeakRow {
        track: TrackFound::Born,
        births: 2,
        confirmed: Some(true),
        decoder: Some(false),
        lost_at: Some(WeakStep::Decoder),
        ..blank_row(st())
    };
    d.closes.insert(TrackCloseReason::NotCw, 1);
    d.closes.insert(TrackCloseReason::Unconfirmed, 2);
    d.open_at_end = 1;
    assert_eq!(note(&d, &tol), "closes unconfirmed:2 notCw:1 open:1");

    let mut c = copied_row(station("N0XYZ", 13_972_009.375, 8.0, 22.58, 12.0));
    c.chars_copied = Some(0);
    c.lost_at = Some(WeakStep::Copy);
    c.best_text = Some("CQ CQ DE K1KBC K1KBC K CQ CQ DE K1KBC K1KBC K".into());
    assert_eq!(note(&c, &tol), "text \"CQ CQ DE K1KBC K1KBC K CQ CQ DE \"");
    // Decoded text is escaped before it reaches a terminal.
    c.best_text = Some("AB\u{1b}[2J".into());
    assert!(!note(&c, &tol).contains('\u{1b}'));

    let mut p = copied_row(station("W1AW", 14_012_340.0, 30.0, 40.0, 20.0));
    p.track = TrackFound::PreExisting;
    p.births = 0;
    p.pre_existing_born_s = Some(0.024);
    p.matched_on_decoder_freq = true;
    p.station.end_estimated = true;
    assert_eq!(
        note(&p, &tol),
        "pre-existing track born at 0.0 s; matched on decoder frequency; end estimated"
    );
    assert_eq!(
        note(
            &copied_row(station("W1AW", 14_012_340.0, 0.0, 45.0, 20.0)),
            &tol
        ),
        ""
    );
}

fn spot(call: &str) -> Spot {
    Spot {
        callsign: call.to_string(),
        freq_hz: 14_012_341.9,
        snr_db: 20.0,
        wpm: 20.0,
        spot_type: manta_spot::SpotType::Cq,
        confidence: 0.9,
        emission_state: manta_spot::EmissionState::Confirmed,
        policy_level: manta_spot::SpotPolicy::Canonical,
        track_id: 1,
        sample_ts: 0,
        rst: None,
        qrl_query: false,
        mode: manta_spot::SpotMode::Cw,
        baud: None,
    }
}

#[test]
fn the_spot_line_says_whether_the_passes_agree() {
    let one = [spot("W1AW")];
    let two = [spot("W1AW"), spot("K1ABC")];
    assert_eq!(
        spot_line(&one, &one),
        "weak-signal report: the report's pass emitted 1 spot, identical to the decode's"
    );
    assert_eq!(
        spot_line(&two, &two),
        "weak-signal report: the report's pass emitted 2 spots, identical to the decode's"
    );
    assert_eq!(
        spot_line(&two, &one),
        "weak-signal report: the report's pass emitted 2 spots and the decode 1; they differ, \
         and the rows describe the report's pass"
    );
    assert_eq!(
        spot_line(&one, &two),
        "weak-signal report: the report's pass emitted 1 spot and the decode 2; they differ, \
         and the rows describe the report's pass"
    );
    // Same count, different spots: still different.
    assert!(spot_line(&[spot("W1AW")], &[spot("W1AX")]).contains("they differ"));
}
