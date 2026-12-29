//! en: `port_speed` (oep-if-link §3): raise the serial link to a UART-bridge probe above its boot
//! speed for a long session (the broker), the way the reference client's `raise_speed` does: try
//! (answered at the speed now) -> switch the host side, 20 ms, confirm -> verify both ways with
//! max_frame-sized frames (oep.link source / sink), pipelined first, then one at a time when that
//! broke -> commit at the new speed when nothing broke; else revert and back to the boot speed.
//! Every trial is reported (what passed, KB/s each way, how many requests in flight, how long), for
//! the broker's log: which rates to try and whether to remember them is decided from what is seen.
//! port_speed, source and sink are `oep.probe.link`'s (oep-if-link), an optional interface found by name.
//! ja: `port_speed`(oep.link)。UART bridge の probe との serial を、長い session(ブローカー)の間だけ起動時の
//! 速さより上げる。参照 client の `raise_speed` と同じ手順。試した結果はすべて返す(ブローカーの log 用)。

use std::time::{Duration, Instant};

use crate::link::{Call, LinkError};
use crate::registry::{core, outcomes, probe_link as link, reject_reasons};
use crate::session::{OepError, Probe};

/// One rate tried.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpeedTrial {
    pub rate: u32,
    /// What the probe said it sets (its UART's nearest), when it took the try.
    pub actual: Option<u32>,
    pub committed: bool,
    /// Requests in flight the verify passed with (0: it did not pass).
    pub inflight: usize,
    pub broken_in: u32,
    pub broken_out: u32,
    /// Frames broken while both ways ran at once.
    pub broken_both: u32,
    pub in_kb_s: f64,
    pub out_kb_s: f64,
    /// Both ways at once, in and out together.
    pub both_kb_s: f64,
    pub elapsed: Duration,
    /// Why it was not used.
    pub why: Option<String>,
}

/// What [`raise_speed`] did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpeedReport {
    /// The probe takes port_speed (describe 0x4E) on a UART bridge this link is.
    pub supported: bool,
    /// The speed the link runs at afterwards.
    pub rate: u32,
    pub trials: Vec<SpeedTrial>,
    pub elapsed: Duration,
    /// The UART bridge's transport index port_speed was sent for (for [`revert`]).
    pub port: Option<u8>,
    /// Why nothing was tried.
    pub why: Option<String>,
}

impl SpeedReport {
    /// One line for a log.
    pub fn summary(&self) -> String {
        if !self.supported || self.trials.is_empty() {
            return format!(
                "port_speed: not tried ({})",
                self.why.as_deref().unwrap_or("nothing to try")
            );
        }
        let trials: Vec<String> = self
            .trials
            .iter()
            .map(|t| {
                let head = format!(
                    "{}{}",
                    t.rate,
                    t.actual
                        .filter(|&a| a != t.rate)
                        .map(|a| format!("(={a})"))
                        .unwrap_or_default()
                );
                if t.committed {
                    format!(
                        "{head} ok in {:.1} / out {:.1} / both {:.1} KB/s inflight {} broken {}/{}/{} {} ms",
                        t.in_kb_s,
                        t.out_kb_s,
                        t.both_kb_s,
                        t.inflight,
                        t.broken_in,
                        t.broken_out,
                        t.broken_both,
                        t.elapsed.as_millis()
                    )
                } else {
                    format!(
                        "{head} no ({}; broken {}/{}/{}) {} ms",
                        t.why.as_deref().unwrap_or("?"),
                        t.broken_in,
                        t.broken_out,
                        t.broken_both,
                        t.elapsed.as_millis()
                    )
                }
            })
            .collect();
        format!(
            "port_speed: at {} after {} ms: {}",
            self.rate,
            self.elapsed.as_millis(),
            trials.join("; ")
        )
    }
}

/// en: The broker's candidates when the user names none: nothing above 500000 (oep-if-link §3
/// leaves the candidates to the host): a CH340 at 921600 passed the verify and still broke
/// 491-byte answers on every upload, while 500000 was clean on it and on a CH552. A faster rate
/// only by the user's explicit choice (`CH32RV_PORT_SPEED`), then with the longer verify.
/// ja: 利用者が選ばないときの候補: 500000 より上は試さない。速い速さは利用者が明示したときだけ。
pub const DEFAULT_RATES: &[u32] = &[500_000];

/// The fastest rate tried without the user's explicit choice.
pub const DEFAULT_MAX_RATE: u32 = 500_000;

const STEP_TRY: u8 = 0x00;
const STEP_COMMIT: u8 = 0x01;
const STEP_REVERT: u8 = 0x02;
/// How long the probe waits for the commit after a try: the verify and some (host guide
/// §17.3.3: 6000 ms for the long verify with duplex).
fn verify_ms(rate: u32) -> u16 {
    if rate > DEFAULT_MAX_RATE { 6000 } else { 2500 }
}
const VERIFY_TIME: Duration = Duration::from_secs(1);
const VERIFY_BYTES: usize = 32 * 1024;
/// What the verify's frames leave of max_frame: source carries at most max_frame − 7 bytes (its
/// answer's header 5 and len 2, oep-if-link §2); sink's request max_frame − 12 (the request
/// header 10 and count 2).
const SOURCE_ROOM: usize = 7;
const SINK_ROOM: usize = 12;

/// The probe's `oep.probe.link` fn (None: it has none).
fn link_fn(p: &mut Probe) -> Option<u16> {
    p.interface(link::NAME).ok().map(|i| i.func)
}

/// The UART bridge's transport index and oep.link's fn, when the probe offers port_speed; else
/// why not.
fn speed_port(p: &mut Probe) -> Result<(u16, u8), String> {
    // en: Only a probe that lists none has no oep.probe.link: a list that failed (an answer lost
    // twice at the boot speed) is asked once more, and then reported as what it was - it once
    // read as "no oep.probe.link" on a probe that has one (V003 jig, 2026-10-06).
    // ja: list に無いときだけ「無い」。list の失敗はもう 1 回聞き、それでも駄目ならその理由を出す。
    let mut found = p.interface(link::NAME);
    if matches!(found, Err(ref e) if !matches!(e, OepError::NoInterface(_))) {
        found = p.interface(link::NAME);
    }
    let func = match found {
        Ok(i) => i.func,
        Err(OepError::NoInterface(_)) => return Err("the probe has no oep.probe.link".into()),
        Err(e) => return Err(format!("looking for oep.probe.link failed: {e}")),
    };
    if !p
        .ops(func)
        .map_err(|e| e.to_string())?
        .is_some_and(|o| o.contains(&link::op::PORT_SPEED))
    {
        return Err("the probe does not declare port_speed".into());
    }
    let tlvs = p.describe(core::FN).map_err(|e| e.to_string())?;
    tlvs.iter()
        .filter(|t| t.tag == core::tlvs::describe::TRANSPORT && t.value.len() >= 2)
        .find(|t| t.value[1] == core::enums::transport_kind::UART_BRIDGE)
        .map(|t| (func, t.value[0]))
        .ok_or_else(|| "the probe has no UART bridge".into())
}

/// baud(u32) step(u8) verify_ms(u16) (oep-if-link §1): the port is the one the request came on.
fn port_speed_body(rate: u32, step: u8, verify_ms: u16) -> Vec<u8> {
    let mut b = rate.to_le_bytes().to_vec();
    b.push(step);
    b.extend_from_slice(&verify_ms.to_le_bytes());
    b
}

/// en: Try `rates` in order on this serial link (its session open) and commit the first that
/// passes; the link is left at that rate (or the boot speed). Errors only when the probe answers
/// at neither the tried rate nor the boot speed.
/// ja: `rates` を順に試し、最初に通ったものに決める。link はその速さ(か起動時の速さ)のまま。
/// `budget` bounds the whole: no new rate is tried after it (each takes about 1.3 s).
/// `by_share`: judge each flow by its share of broken frames (at most 5 %, at least 16 frames)
/// instead of failing at the first one - right for a probe that goes back on its
/// own only at 3 broken frames in a row (oep-probe-arduino 0.0.27 and up).
pub fn raise_speed(
    p: &mut Probe,
    rates: &[u32],
    budget: Duration,
    by_share: bool,
) -> Result<SpeedReport, OepError> {
    let t0 = Instant::now();
    let mut report = SpeedReport {
        rate: p.link().baud().unwrap_or(0),
        ..SpeedReport::default()
    };
    if p.link().base_baud().is_none() {
        report.why = Some("the link is not a serial port".into());
        return Ok(report);
    }
    if p.session_id().is_none() {
        report.why = Some("no session (the rate lasts as long as one)".into());
        return Ok(report);
    }
    let (func, port) = match speed_port(p) {
        Ok(fp) => fp,
        Err(why) => {
            report.why = Some(why);
            return Ok(report);
        }
    };
    report.supported = true;
    report.port = Some(port);
    let full = usize::from(p.limits().max_inflight.max(1));
    for &rate in rates {
        if t0.elapsed() >= budget {
            report.why = Some(format!("out of time ({} ms)", budget.as_millis()));
            break;
        }
        // The verify's requests go without the session (lock-free) and do not renew the lease.
        p.keepalive()?;
        let started = Instant::now();
        let mut trial = SpeedTrial {
            rate,
            ..SpeedTrial::default()
        };
        let tried = p.call(
            func,
            link::op::PORT_SPEED,
            port_speed_body(rate, STEP_TRY, verify_ms(rate)),
        );
        match tried {
            Ok(r) if r.succeeded() => {
                trial.actual = r
                    .payload
                    .get(..4)
                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            }
            Ok(r) => {
                let unknown = r.resolution
                    == crate::codec::Resolution::Rejected(reject_reasons::UNKNOWN_OPERATION);
                if unknown {
                    report.supported = false;
                    report.why = Some("the probe does not take port_speed".into());
                    break;
                }
                let unsupported =
                    r.resolution == crate::codec::Resolution::Rejected(reject_reasons::UNSUPPORTED);
                trial.why = Some(if unsupported {
                    "the probe's UART cannot make it".into()
                } else {
                    format!("refused ({:?})", r.resolution)
                });
                trial.elapsed = started.elapsed();
                report.trials.push(trial);
                if unsupported {
                    continue;
                }
                break; // wrong port, locked, ...: nothing else will do better
            }
            Err(_) => {
                // It may have switched: wait it out at the boot speed.
                trial.why = Some("no answer to the try".into());
                trial.elapsed = started.elapsed();
                report.trials.push(trial);
                if !p.link().back_to_base(wait_back(rate)) {
                    return Err(OepError::Link(LinkError::Timeout(wait_back(rate))));
                }
                continue;
            }
        }
        p.link().set_baud(rate)?;
        // The switch-over may cost the first frame: a few confirms find the new rate.
        let heard = (0..3).any(|_| p.link().confirm_raw(Duration::from_millis(200)));
        let mut ok = heard;
        if heard {
            // As the link will run (pipelined), then one at a time if that broke.
            let tries: &[usize] = if full == 1 { &[1] } else { &[full, 1] };
            for &n in tries {
                trial.broken_in = 0;
                trial.broken_out = 0;
                trial.broken_both = 0;
                ok = verify(p, func, rate, n, &mut trial, by_share);
                if ok {
                    trial.inflight = n;
                    break;
                }
                let _ = (0..3).any(|_| p.link().confirm_raw(Duration::from_millis(200)));
            }
        }
        if ok {
            let committed = p
                .call(
                    func,
                    link::op::PORT_SPEED,
                    port_speed_body(rate, STEP_COMMIT, 0),
                )
                .ok()
                .is_some_and(|r| r.succeeded());
            if committed {
                trial.committed = true;
                p.link().inflight_cap = if trial.inflight < full {
                    trial.inflight
                } else {
                    0
                };
                trial.elapsed = started.elapsed();
                report.rate = rate;
                report.trials.push(trial);
                report.elapsed = t0.elapsed();
                return Ok(report);
            }
            trial.why = Some("the commit failed".into());
        } else {
            trial.why = Some(if heard {
                "frames broke".into()
            } else {
                "no confirm at the new rate".into()
            });
            // Lost at that rate is fine: the probe goes back by itself.
            let session = p.session_id();
            let _ = p.link().exchange_once(
                vec![Call {
                    func,
                    op: link::op::PORT_SPEED,
                    session,
                    payload: port_speed_body(rate, STEP_REVERT, 0),
                }],
                1,
                Duration::from_millis(300),
            );
        }
        trial.elapsed = started.elapsed();
        report.trials.push(trial);
        if !p.link().back_to_base(wait_back(rate)) {
            return Err(OepError::Link(LinkError::Timeout(wait_back(rate))));
        }
        report.rate = p.link().baud().unwrap_or(0);
    }
    report.elapsed = t0.elapsed();
    Ok(report)
}

/// The probe's verify_ms and some: a probe still trying goes back after that.
fn wait_back(rate: u32) -> Duration {
    Duration::from_millis(u64::from(verify_ms(rate)) + 1500)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    In,
    Out,
    Both,
}

/// en: How much data a source answer carries when it is right: len(u16) and that many bytes, byte k
/// being k & 0xFF. A probe may return less than was asked for - max_frame is what it receives -
/// but no less than 57 bytes, so its own len is what counts (oep-if-link §2, oep-spec 70be63d).
/// ja: 正しい source の答えが運んだ量。probe は求めた長さより短く返してよい(少なくても 57)ので、答えの
/// len で数える。
fn source_len(payload: &[u8], asked: usize) -> Option<usize> {
    const LEAST: usize = 57;
    let (head, data) = payload.split_at_checked(2)?;
    let len = usize::from(u16::from_le_bytes([head[0], head[1]]));
    (len == data.len()
        && (LEAST.min(asked)..=asked).contains(&len)
        && data.iter().enumerate().all(|(k, &b)| b == k as u8))
    .then_some(len)
}

/// en: Both ways with max_frame-sized frames, `inflight` at a time: source (in), sink (out), then
/// the two interleaved (both); stops at the first frame that breaks.
/// ja: 両方向に max_frame の大きさで流す(in、次に out)。最初に壊れた所で止める。
fn verify(
    p: &mut Probe,
    func: u16,
    rate: u32,
    inflight: usize,
    trial: &mut SpeedTrial,
    by_share: bool,
) -> bool {
    let limits = p.limits();
    let max_frame = usize::from(limits.max_frame);
    let n_in = max_frame.saturating_sub(SOURCE_ROOM);
    let n_out = max_frame.saturating_sub(SINK_ROOM);
    // The wait floor of oep-core §4.4 for each source / sink: host_wait_add_ms plus the
    // transfer time of a UART bridge, (L + max_frame x (1 + notify_pending_max_frames)) x 10 / baud,
    // L the request's frame length on the wire (at most max_frame and its framing).
    let transfer = (max_frame + 8) as f64
        * (2 + crate::registry::timing::NOTIFY_PENDING_MAX_FRAMES) as f64
        * 10.0
        / f64::from(rate.max(1));
    let timeout = Duration::from_millis(u64::from(crate::registry::timing::HOST_WAIT_ADD_MS))
        + Duration::from_secs_f64(transfer);
    let mut sink: Vec<u8> = (n_out as u16).to_le_bytes().to_vec();
    sink.extend((0..n_out).map(|k| (k * 7) as u8));
    // In, out, then both at once: a line may carry each way alone and break when both run
    // (oep-if-link §3; a CH340 at 921600 under a fixture UART's stream, 2026-10-01).
    for phase in [Phase::In, Phase::Out, Phase::Both] {
        if phase != Phase::In && p.keepalive().is_err() {
            return false;
        }
        // en: Above 500000 (the user's explicit choice) each way runs a full second with no byte
        // cap, as use does (oep-if-link §3 host obligation 7: source and sink >= 1 s each at the
        // in-flight count of use); up to it, half a second or 16 KiB each way.
        // ja: 500000 より上(利用者の明示)は各方向 1 秒、バイト数で打ち切らない。
        let long = rate > DEFAULT_MAX_RATE;
        let limit = if phase == Phase::Both || long {
            VERIFY_TIME
        } else {
            VERIFY_TIME / 2
        };
        let cap = if long { usize::MAX } else { VERIFY_BYTES / 2 };
        let started = Instant::now();
        let mut moved = 0usize;
        let mut broken = 0u32;
        let mut frames = 0u32;
        while moved < cap && started.elapsed() < limit {
            let kinds: Vec<bool> = (0..inflight * 2)
                .map(|k| match phase {
                    Phase::In => true,
                    Phase::Out => false,
                    Phase::Both => k % 2 == 0,
                })
                .collect();
            let calls: Vec<Call> = kinds
                .iter()
                .map(|&inward| {
                    if inward {
                        Call {
                            func,
                            op: link::op::SOURCE,
                            session: None,
                            payload: (n_in as u32).to_le_bytes().to_vec(),
                        }
                    } else {
                        Call {
                            func,
                            op: link::op::SINK,
                            session: None,
                            payload: sink.clone(),
                        }
                    }
                })
                .collect();
            let sent = calls.len();
            let replies = p.link().exchange_once(calls, inflight, timeout);
            // What each good answer moved, up to the first that did not come or came wrong.
            let sizes: Vec<usize> = replies
                .iter()
                .zip(&kinds)
                .map_while(|(r, inward)| {
                    (r.resolution == crate::codec::Resolution::Completed(outcomes::SUCCESS))
                        .then_some(())
                        .and_then(|()| {
                            if *inward {
                                source_len(&r.payload, n_in)
                            } else {
                                Some(n_out)
                            }
                        })
                })
                .collect();
            let good = sizes.len();
            moved += sizes.iter().sum::<usize>();
            // en: Only the first answer that did not come (or came wrong) is a broken frame: the
            // link stops waiting there, so the requests behind it were not measured and count
            // neither way (counting them all overstated one break up to the batch size: "broken
            // 0/0/6" on the V003 jig, 2026-10-02).
            // ja: 壊れに数えるのは、来なかった(か違った)最初の 1 つだけ。後ろは測っていないので数えない。
            frames += good as u32 + u32::from(good < sent);
            if good < sent {
                broken += 1;
                if !by_share {
                    break;
                }
                // Back in step before going on (what broke may have left bytes on the line).
                let _ = (0..3).any(|_| p.link().confirm_raw(Duration::from_millis(200)));
            }
        }
        let kb_s = moved as f64 / started.elapsed().as_secs_f64().max(1e-6) / 1000.0;
        match phase {
            Phase::In => {
                trial.in_kb_s = kb_s;
                trial.broken_in = broken;
            }
            Phase::Out => {
                trial.out_kb_s = kb_s;
                trial.broken_out = broken;
            }
            Phase::Both => {
                trial.both_kb_s = kb_s;
                trial.broken_both = broken;
            }
        }
        let failed = if by_share {
            frames < 16 || broken * 20 > frames
        } else {
            broken > 0
        };
        if failed {
            return false;
        }
    }
    true
}

/// en: Back to the boot speed together with the probe (oep-if-link §3: the host, which counts the
/// broken frames, lowers first): port_speed revert at the speed now (answered there, lost is
/// fine: the probe goes back on its own too), then the host side, confirmed. True when the link
/// answers at the boot speed. ja: probe と揃って起動時の速さに戻る(戻すを今の速さで送り、host も
/// 戻して confirm)。
pub fn revert(p: &mut Probe) -> bool {
    let Some(base) = p.link().base_baud() else {
        return false;
    };
    if p.link().baud() == Some(base) {
        return true;
    }
    let rate = p.link().baud().unwrap_or(base);
    let session = p.session_id();
    let Some(func) = link_fn(p) else {
        return p.link().back_to_base(wait_back(rate));
    };
    let _ = p.link().exchange_once(
        vec![Call {
            func,
            op: link::op::PORT_SPEED,
            session,
            payload: port_speed_body(rate, STEP_REVERT, 0),
        }],
        1,
        Duration::from_millis(300),
    );
    p.link().back_to_base(wait_back(rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_answer_counts_by_its_own_len() {
        let answer = |len: usize, n: usize| {
            let mut a = (len as u16).to_le_bytes().to_vec();
            a.extend((0..n).map(|k| k as u8));
            a
        };
        assert_eq!(source_len(&answer(1017, 1017), 1017), Some(1017));
        // A probe whose answers are shorter than its max_frame, down to 57 bytes.
        assert_eq!(source_len(&answer(505, 505), 1017), Some(505));
        assert_eq!(source_len(&answer(57, 57), 1017), Some(57));
        assert_eq!(source_len(&answer(56, 56), 1017), None);
        assert_eq!(source_len(&answer(40, 40), 40), Some(40));
        // Cut short, too long, a wrong byte, no len at all.
        assert_eq!(source_len(&answer(505, 504), 1017), None);
        assert_eq!(source_len(&answer(1018, 1018), 1017), None);
        let mut wrong = answer(300, 300);
        wrong[290] ^= 1;
        assert_eq!(source_len(&wrong, 1017), None);
        assert_eq!(source_len(&[1], 1017), None);
    }
}
