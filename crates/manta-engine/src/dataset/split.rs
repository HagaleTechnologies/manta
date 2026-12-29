//! MAN-674: the day-based train/test split recorded in a dataset's
//! `split.json`. Whole UTC days go to one side, so no transmission (which
//! never crosses midnight) can appear in both. A day's side depends only on
//! its own hash, except for the fix-up that keeps each side non-empty and
//! for days a person names as test; once assigned, a day never moves, so
//! the exceptions stay stable as the dataset grows.

use super::stable_hash;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The `schema` value of `split.json`.
pub const SPLIT_SCHEMA: &str = "manta-dataset-split.v1";

/// The rule, in words, recorded in `split.json`'s `rule` field.
pub const SPLIT_RULE: &str = "a UTC day is test when stable_hash(\"manta-dataset-split-v1:\" + day) % 5 == 0, where stable_hash is FNV-1a 64 followed by the splitmix64 finalizer; once 3 days exist each side has at least one day (the lowest-hash new day is forced to test, or the highest-hash hash-test day is forced to train); days named by --test-day are test; an assigned day never moves";

/// Days needed before any day gets a side.
const MIN_DAYS: usize = 3;

/// One in this many days goes to test by hash.
const TEST_MODULUS: u64 = 5;

/// Which side of the split a day is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Side {
    Train,
    Test,
}

/// Why a day is on its side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Why {
    /// Its hash put it there.
    Hash,
    /// The fix-up moved it so that neither side is empty.
    Forced,
    /// A person named it a test day with `--test-day`.
    Named,
}

/// One UTC day in the dataset; `side` and `why` are `None` until the
/// dataset holds three days.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayEntry {
    /// `YYYY-MM-DD`.
    pub day: String,
    pub side: Option<Side>,
    pub why: Option<Why>,
}

/// Whether the dataset holds enough days to assign sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SplitStatus {
    NeedsThreeDays,
    Assigned,
}

/// The whole of `split.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitState {
    pub schema: String,
    pub rule: String,
    pub status: SplitStatus,
    /// Every day ever named with `--test-day`, sorted, including days that
    /// have not arrived yet.
    pub named_test_days: Vec<String>,
    /// Sorted by day.
    pub days: Vec<DayEntry>,
}

impl SplitState {
    /// The split of a dataset with no days.
    pub fn empty() -> Self {
        Self {
            schema: SPLIT_SCHEMA.to_string(),
            rule: SPLIT_RULE.to_string(),
            status: SplitStatus::NeedsThreeDays,
            named_test_days: Vec::new(),
            days: Vec::new(),
        }
    }

    /// The side `day` is on; `None` for an unassigned or absent day.
    pub fn side_of(&self, day: &str) -> Option<Side> {
        self.days.iter().find(|e| e.day == day).and_then(|e| e.side)
    }
}

/// The hash that decides a day's side.
pub fn split_hash(day: &str) -> u64 {
    stable_hash(&format!("manta-dataset-split-v1:{day}"))
}

/// Refuses a named test day that is already an assigned train day. The
/// export calls this before any work, so a refused run writes nothing.
pub fn check_test_days(prev: &SplitState, test_days: &[String]) -> Result<(), String> {
    for day in test_days {
        if prev.side_of(day) == Some(Side::Train) {
            return Err(format!(
                "{day} is already a train day in split.json; it cannot become a test day"
            ));
        }
    }
    Ok(())
}

/// Adds `days_present` and `test_days` to `prev` under [`SPLIT_RULE`].
pub fn assign_split(
    prev: &SplitState,
    days_present: &BTreeSet<String>,
    test_days: &[String],
) -> Result<SplitState, String> {
    assign_split_with(prev, days_present, test_days, split_hash)
}

/// [`assign_split`] with the day hash injected, so the fix-up's rare
/// branches can be tested.
pub fn assign_split_with(
    prev: &SplitState,
    days_present: &BTreeSet<String>,
    test_days: &[String],
    hash: impl Fn(&str) -> u64,
) -> Result<SplitState, String> {
    check_test_days(prev, test_days)?;
    let named: BTreeSet<String> = prev
        .named_test_days
        .iter()
        .chain(test_days.iter())
        .cloned()
        .collect();
    let mut all: BTreeSet<String> = prev.days.iter().map(|e| e.day.clone()).collect();
    all.extend(days_present.iter().cloned());

    let mut days: Vec<DayEntry> = all
        .iter()
        .map(|day| {
            prev.days
                .iter()
                .find(|e| &e.day == day && e.side.is_some())
                .cloned()
                .unwrap_or_else(|| DayEntry {
                    day: day.clone(),
                    side: None,
                    why: None,
                })
        })
        .collect();

    let mut status = SplitStatus::NeedsThreeDays;
    if days.len() >= MIN_DAYS {
        status = SplitStatus::Assigned;
        // Indices of the days assigned in this call.
        let fresh: Vec<usize> = (0..days.len())
            .filter(|&i| days[i].side.is_none())
            .collect();
        for &i in &fresh {
            let e = &mut days[i];
            let (side, why) = if named.contains(&e.day) {
                (Side::Test, Why::Named)
            } else if hash(&e.day).is_multiple_of(TEST_MODULUS) {
                (Side::Test, Why::Hash)
            } else {
                (Side::Train, Why::Hash)
            };
            e.side = Some(side);
            e.why = Some(why);
        }
        let has = |days: &[DayEntry], side: Side| days.iter().any(|e| e.side == Some(side));
        if !has(&days, Side::Test) {
            // Every fresh day is a hash-train day here: a named day is test.
            let pick = fresh
                .iter()
                .copied()
                .filter(|&i| days[i].why == Some(Why::Hash))
                .min_by(|&a, &b| {
                    (hash(&days[a].day), &days[a].day).cmp(&(hash(&days[b].day), &days[b].day))
                });
            if let Some(i) = pick {
                days[i].side = Some(Side::Test);
                days[i].why = Some(Why::Forced);
            }
        }
        if !has(&days, Side::Train) {
            let pick = fresh
                .iter()
                .copied()
                .filter(|&i| days[i].why == Some(Why::Hash) && days[i].side == Some(Side::Test))
                .max_by(|&a, &b| {
                    (hash(&days[a].day), &days[a].day).cmp(&(hash(&days[b].day), &days[b].day))
                });
            match pick {
                Some(i) => {
                    days[i].side = Some(Side::Train);
                    days[i].why = Some(Why::Forced);
                }
                None => {
                    let list: Vec<&str> = days.iter().map(|e| e.day.as_str()).collect();
                    return Err(format!(
                        "every day in the dataset is named a test day ({}); at least one must be train",
                        list.join(", ")
                    ));
                }
            }
        }
    }

    Ok(SplitState {
        schema: SPLIT_SCHEMA.to_string(),
        rule: SPLIT_RULE.to_string(),
        status,
        named_test_days: named.into_iter().collect(),
        days,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(days: &[&str]) -> BTreeSet<String> {
        days.iter().map(|d| d.to_string()).collect()
    }

    fn owned(days: &[&str]) -> Vec<String> {
        days.iter().map(|d| d.to_string()).collect()
    }

    fn sides(s: &SplitState) -> Vec<(String, Option<Side>, Option<Why>)> {
        s.days
            .iter()
            .map(|e| (e.day.clone(), e.side, e.why))
            .collect()
    }

    fn entry(
        day: &str,
        side: Option<Side>,
        why: Option<Why>,
    ) -> (String, Option<Side>, Option<Why>) {
        (day.to_string(), side, why)
    }

    #[test]
    fn stable_hash_matches_the_recorded_values() {
        assert_eq!(split_hash("2026-12-17"), 0xe3cf_c61f_3d09_833b);
        assert_eq!(split_hash("2026-12-14"), 0x3f48_180c_ae26_037c);
        assert_eq!(split_hash("2026-12-16"), 0x1f7d_dea3_6cba_b69b);
        assert_eq!(split_hash("2026-12-18"), 0x6de3_3934_1f30_b412);
        assert_eq!(split_hash("2026-12-19"), 0x7950_b8de_21ca_0bf8);
    }

    #[test]
    fn three_days_are_needed_before_any_side() {
        let s = assign_split(&SplitState::empty(), &set(&["2026-12-16"]), &[]).unwrap();
        assert_eq!(s.status, SplitStatus::NeedsThreeDays);
        assert_eq!(sides(&s), vec![entry("2026-12-16", None, None)]);
        let s = assign_split(&s, &set(&["2026-12-17"]), &[]).unwrap();
        assert_eq!(s.status, SplitStatus::NeedsThreeDays);
        assert!(s.days.iter().all(|e| e.side.is_none() && e.why.is_none()));
        let s = assign_split(&s, &set(&["2026-12-18"]), &[]).unwrap();
        assert_eq!(s.status, SplitStatus::Assigned);
        assert!(s.days.iter().all(|e| e.side.is_some() && e.why.is_some()));
        assert_eq!(s.schema, SPLIT_SCHEMA);
        assert_eq!(s.rule, SPLIT_RULE);
    }

    #[test]
    fn a_side_with_no_day_gets_one_forced() {
        // None of 12-16, 12-17, 12-18 hashes to test: the lowest (hash, day)
        // new day, 12-16, is forced to test.
        let s = assign_split(
            &SplitState::empty(),
            &set(&["2026-12-16", "2026-12-17", "2026-12-18"]),
            &[],
        )
        .unwrap();
        assert_eq!(
            sides(&s),
            vec![
                entry("2026-12-16", Some(Side::Test), Some(Why::Forced)),
                entry("2026-12-17", Some(Side::Train), Some(Why::Hash)),
                entry("2026-12-18", Some(Side::Train), Some(Why::Hash)),
            ]
        );
        // A hash that makes every day test: the highest (hash, day) day,
        // here 12-17, is forced to train.
        let every_test = |d: &str| u64::from(d.as_bytes()[9]) * 5;
        let s = assign_split_with(
            &SplitState::empty(),
            &set(&["2026-12-14", "2026-12-16", "2026-12-17"]),
            &[],
            every_test,
        )
        .unwrap();
        assert_eq!(
            sides(&s),
            vec![
                entry("2026-12-14", Some(Side::Test), Some(Why::Hash)),
                entry("2026-12-16", Some(Side::Test), Some(Why::Hash)),
                entry("2026-12-17", Some(Side::Train), Some(Why::Forced)),
            ]
        );
        // Ties on the hash fall to the day.
        let s = assign_split_with(
            &SplitState::empty(),
            &set(&["2026-12-14", "2026-12-16", "2026-12-17"]),
            &[],
            |_| 0,
        )
        .unwrap();
        assert_eq!(s.side_of("2026-12-17"), Some(Side::Train));
        assert_eq!(s.side_of("2026-12-14"), Some(Side::Test));
    }

    #[test]
    fn every_day_named_test_is_refused() {
        let days = ["2026-12-14", "2026-12-16", "2026-12-17"];
        let err = assign_split(&SplitState::empty(), &set(&days), &owned(&days)).unwrap_err();
        assert!(err.contains("2026-12-14, 2026-12-16, 2026-12-17"), "{err}");
        assert!(err.contains("at least one must be train"), "{err}");
    }

    #[test]
    fn a_named_day_cannot_leave_train() {
        let s = assign_split(
            &SplitState::empty(),
            &set(&["2026-12-16", "2026-12-17", "2026-12-18"]),
            &[],
        )
        .unwrap();
        let named = owned(&["2026-12-17"]);
        let err = check_test_days(&s, &named).unwrap_err();
        assert_eq!(
            err,
            "2026-12-17 is already a train day in split.json; it cannot become a test day"
        );
        let err = assign_split(&s, &set(&["2026-12-20"]), &named).unwrap_err();
        assert!(err.contains("2026-12-17 is already a train day"), "{err}");
        // Naming an existing test day is fine.
        assert!(check_test_days(&s, &owned(&["2026-12-16"])).is_ok());
    }

    #[test]
    fn a_named_day_waits_for_its_day() {
        let s = assign_split(
            &SplitState::empty(),
            &set(&["2026-12-16", "2026-12-17", "2026-12-18"]),
            &owned(&["2026-12-19"]),
        )
        .unwrap();
        assert_eq!(s.named_test_days, owned(&["2026-12-19"]));
        assert_eq!(s.days.len(), 3);
        assert_eq!(s.side_of("2026-12-19"), None);
        let s = assign_split(&s, &set(&["2026-12-19"]), &[]).unwrap();
        assert_eq!(s.named_test_days, owned(&["2026-12-19"]));
        assert_eq!(s.side_of("2026-12-19"), Some(Side::Test));
        assert_eq!(
            s.days.iter().find(|e| e.day == "2026-12-19").unwrap().why,
            Some(Why::Named)
        );
        // A day named before three days exist is test once they do.
        let s = assign_split(
            &SplitState::empty(),
            &set(&["2026-12-17"]),
            &owned(&["2026-12-17"]),
        )
        .unwrap();
        assert_eq!(s.side_of("2026-12-17"), None);
        let s = assign_split(&s, &set(&["2026-12-18", "2026-12-20"]), &[]).unwrap();
        assert_eq!(s.side_of("2026-12-17"), Some(Side::Test));
    }

    #[test]
    fn assigned_days_never_move() {
        // The whole sequence AC10 runs through the export.
        let s1 = assign_split(&SplitState::empty(), &set(&["2026-12-16"]), &[]).unwrap();
        assert_eq!(s1.status, SplitStatus::NeedsThreeDays);
        let s2 = assign_split(&s1, &set(&["2026-12-17"]), &[]).unwrap();
        assert_eq!(s2.status, SplitStatus::NeedsThreeDays);
        let s3 = assign_split(&s2, &set(&["2026-12-18"]), &[]).unwrap();
        assert_eq!(
            sides(&s3),
            vec![
                entry("2026-12-16", Some(Side::Test), Some(Why::Forced)),
                entry("2026-12-17", Some(Side::Train), Some(Why::Hash)),
                entry("2026-12-18", Some(Side::Train), Some(Why::Hash)),
            ]
        );
        let s4 = assign_split(&s3, &set(&["2026-12-14"]), &[]).unwrap();
        assert_eq!(
            s4.days[0],
            DayEntry {
                day: "2026-12-14".into(),
                side: Some(Side::Test),
                why: Some(Why::Hash)
            }
        );
        for e in &s3.days {
            assert!(s4.days.contains(e));
        }
        let s5 = assign_split(&s4, &set(&["2026-12-19"]), &owned(&["2026-12-19"])).unwrap();
        assert_eq!(s5.named_test_days, owned(&["2026-12-19"]));
        assert_eq!(s5.side_of("2026-12-19"), Some(Side::Test));
        assert_eq!(s5.days.last().unwrap().why, Some(Why::Named));
        for e in &s4.days {
            assert!(s5.days.contains(e));
        }
        let err = assign_split(&s5, &set(&["2026-12-20"]), &owned(&["2026-12-17"])).unwrap_err();
        assert!(err.contains("2026-12-17 is already a train day"), "{err}");
        // Re-adding days already present changes nothing, even under a hash
        // that would now decide otherwise.
        let again =
            assign_split_with(&s5, &set(&["2026-12-16", "2026-12-17"]), &[], |_| 0).unwrap();
        assert_eq!(again, s5);
        // The JSON form round-trips, camelCase and lower-case sides.
        let json = serde_json::to_string(&s5).unwrap();
        assert!(
            json.contains("\"namedTestDays\":[\"2026-12-19\"]"),
            "{json}"
        );
        assert!(json.contains("\"status\":\"assigned\""), "{json}");
        assert!(
            json.contains("{\"day\":\"2026-12-16\",\"side\":\"test\",\"why\":\"forced\"}"),
            "{json}"
        );
        let back: SplitState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s5);
        let empty = serde_json::to_string(&s1).unwrap();
        assert!(
            empty.contains("\"status\":\"needsThreeDays\"")
                && empty.contains("{\"day\":\"2026-12-16\",\"side\":null,\"why\":null}"),
            "{empty}"
        );
    }
}
