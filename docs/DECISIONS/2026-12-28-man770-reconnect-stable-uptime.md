# MAN-770: a session must stay up a minute to restart the reconnect ladder

Date: 2026-12-28. Ticket: MAN-770. Baseline: main `c1c810964c32220bc4f80998d51d1af09adec523`. Status: accepted.

## Problem

Every reconnect loop reset its wait to 1 s as soon as a session got as far as login (`[[rbn_uplink]]`, skimmer relay), its first spot line (the `[rbn_compare]` feed), its first sample (`ReconnectingSource`) or its first valid packet (the HPSDR group). A server that accepts the login and then hangs up was therefore retried once a second forever. The planning phase reproduced a 1.00 s gap between every session in all four loops the ticket names. That is up to 86,400 logins and 86,400 WARN lines a day; the figure is an upper bound because it ignores connect and login time. `[rbn_compare]` is opt-in (off by default), and `telnet.reversebeacon.net` is only its default host.

## Decision

1. D1. `manta-server::backoff::STABLE_UPTIME` is 60 s, compared with `>=`. It equals `MAX_BACKOFF` and the feed's 60 s idle timeout, so a feed that sends one spot and idles out counts as stable and still makes at most one login per 61 s.
2. D2. A lost session reports `AttemptOutcome::Disconnected { up_for }`. The variant still means "the stream was delivering", so `ReconnectingSource` keeps reporting a stall for a short productive loss (MAN-201). Only `AttemptOutcome::was_stable()` (`up_for >= STABLE_UPTIME`) restarts the ladder. A shorter session climbs exactly like `NeverConnected`.
3. D3. `up_for` runs from the productive point to the loss, on the clock each loop already sleeps on. The productive point is the completed login write (uplink, skimmer relay), the first non-`NotSpot` line (feed), the first non-empty read (`ReconnectingSource`) or the first valid packet (HPSDR group). The server loops use `tokio::time::Instant`, `ReconnectingSource` uses `ReconnectEnv::now()`, and the HPSDR group uses its group clock.
4. D4. Each loop keeps its ordering. The uplink, feed and skimmer relay sleep the current rung, then climb (`backoff::sleep_then_climb`): ten short sessions wait 1, 2, 4, 8, 16, 32, 60, 60, 60 s, and a stable loss waits 1 s and leaves the rung at 1 s (MAN-44 CR-2), so the waits after it are 1, 1, 2, 4 s. `ReconnectingSource` and the HPSDR group climb, then sleep (`backoff::next_backoff`). For them a short productive loss climbs one rung above the wait that preceded the session; a first connection had no wait before it, so its short loss still waits 1 s. A source that keeps delivering a little and dropping waits 1, 2, 4 ... 60 s (a 5 s-capped source 1, 2, 4, 5, 5 s); MAN-533's never-productive `[2, 4]` is unchanged.
5. D5. The HPSDR group is in scope. It carried a fifth copy of the reset rule, and "one policy" would be false without it.
6. D6. Callsign lookup sets `INITIAL_BACKOFF` directly after an answered lookup. An answered QRZ request is not a timed session, so it no longer passes through `Disconnected`. Its behaviour is unchanged.
7. D7. No jitter. There is one client per target per process, and the fake-clock tests stay deterministic.

`INITIAL_BACKOFF` (1 s), `MAX_BACKOFF` (60 s) and the never-connected ladders do not change. The worst case for any loop is about one login per 61 s (about 1,416 a day). An uplink target that logs in and hangs up within 2 s gets 15 attempts in 10 minutes instead of about 200.

## Supersedes

This record supersedes one sentence of [MAN-73](2026-10-05-man73-source-reconnect.md#shared-backoff-policy): "`ReconnectingSource` instead updates-then-sleeps, so a connection that was productive and then drops always waits exactly the 1s initial backoff, not whatever long backoff preceded it." That now holds only for a connection that was productive for at least `STABLE_UPTIME`.

## Residual

After a flapping `[rbn_compare]` feed the comparator's "unknown" window lasts longer, because the feed is retried less often. SDRconnect and TCI inputs, capped at 5 s, now climb 1, 2, 4, 5 s instead of retrying every second. Whether RBN's server drops an existing session when the same callsign logs in again (two programs on one callsign evicting each other) is not verified; the manta-side loop is.

## Tests

`ten_short_sessions_wait_1_2_4_8_16_32_60_60_60`, `login_then_hangup_in_2_s_makes_fewer_than_20_attempts_in_10_minutes`, `a_stable_loss_waits_1_s_and_restarts_the_ladder`, `a_short_session_climbs_like_a_failed_connect`, `a_session_up_for_exactly_the_threshold_restarts_the_ladder` and `a_zero_rung_climbs_to_the_initial_backoff` pin the policy in `backoff.rs`. `a_feed_that_drops_after_one_spot_is_retried_on_a_growing_ladder`, `reconnects_with_backoff_after_close`, `a_feed_session_that_stayed_up_a_minute_restarts_the_ladder`, `a_target_that_hangs_up_after_login_is_retried_on_a_growing_ladder`, `a_session_that_stayed_up_restarts_the_ladder_at_once`, `a_skimmer_that_hangs_up_after_login_is_retried_on_a_growing_ladder` and `a_skimmer_session_that_stayed_up_restarts_the_ladder` prove the server loops over real sockets. `a_source_that_delivers_and_drops_within_a_minute_climbs_the_ladder`, `a_capped_source_that_keeps_dropping_climbs_to_its_cap`, `a_source_that_held_a_minute_restarts_the_ladder`, `failed_reopens_back_off_2_4_8_16_32_60_60_then_reset_after_recovery` and `a_generation_that_delivers_and_fails_within_a_minute_climbs_the_ladder` cover `ReconnectingSource` and the HPSDR group.
