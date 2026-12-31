//! An opt-in heartbeat extension. Only the weekly window leaves this machine.
use super::{Process, server};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn parse(host: &str, data: &Value, now: u64) -> Option<Value> {
    let (window, observed, reset) = match host {
        "muse" => {
            let allowance = &data["allowance"];
            let weekly = &allowance["weekly"];
            (
                weekly,
                allowance["asOfMs"].as_u64()? / 1000,
                weekly["resetsAtMs"].as_u64()? / 1000,
            )
        }
        "codex" => {
            let weekly = [&data["primary"], &data["secondary"]]
                .into_iter()
                .find(|window| window["windowDurationMins"] == 10080)?;
            (weekly, now, weekly["resetsAt"].as_u64()?)
        }
        _ => return None,
    };
    let used = window["usedPercent"].as_f64()?;
    if !(0.0..=100.0).contains(&used)
        || observed > now + 30
        || now.saturating_sub(observed) >= 600
        || reset <= now
        || reset <= observed
        || reset > now + 8 * 86400
    {
        return None;
    }
    Some(json!({"remaining":100.0-used,"observed":observed,"reset":reset}))
}

fn probe(host: &str, dir: &Path) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let data = match host {
        "codex" => server::weekly_limits(dir, deadline)?,
        "muse" => {
            let mut worker = Process::spawn(
                Command::new("muse")
                    .args(["usage", "--json"])
                    .current_dir(dir)
                    .stdin(Stdio::null()),
            )
            .ok()?;
            let frame = worker.next(deadline).ok()?;
            worker.finish().ok()?;
            frame
        }
        _ => return None,
    };
    parse(
        host,
        &data,
        SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs(),
    )
}

#[derive(Default)]
pub(crate) struct Meter {
    pending: Option<JoinHandle<Option<Value>>>,
    next: Option<Instant>,
}

impl Meter {
    pub(crate) fn report(&mut self, host: &str, dir: &Path, report: &mut Value) {
        if !matches!(host, "codex" | "muse") {
            return;
        }
        let now = Instant::now();
        if self.pending.as_ref().is_some_and(|job| job.is_finished())
            && let Some(data) = self
                .pending
                .take()
                .and_then(|job| job.join().ok().flatten())
        {
            if data["remaining"].as_f64().is_some_and(|r| r < 10.0) {
                self.next = Some(now + Duration::from_secs(60));
            }
            report["quota"] = data;
        }
        if self.pending.is_none() && self.next.is_none_or(|t| t <= now) {
            let path = dir.to_owned();
            let host = host.to_owned();
            self.next = Some(now + Duration::from_secs(300));
            self.pending = std::thread::Builder::new()
                .spawn(move || probe(&host, &path))
                .ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    #[ignore = "requires signed-in Muse and Codex accounts with weekly windows"]
    fn quota_local_providers() {
        let cwd = std::env::current_dir().unwrap();
        for host in ["muse", "codex"] {
            let frame = probe(host, &cwd)
                .unwrap_or_else(|| panic!("{host} returned no current weekly window"));
            assert_eq!(frame.as_object().unwrap().len(), 3);
        }
    }

    #[test]
    fn quota_picks_weekly_window_on_either_codex_slot() {
        for slot in ["primary", "secondary"] {
            let limits =
                json!({slot:{"windowDurationMins":10080,"usedPercent":91,"resetsAt":4000}});
            assert_eq!(
                parse("codex", &limits, 100).unwrap(),
                json!({"remaining":9.0,"observed":100,"reset":4000})
            );
        }
        let short = json!({"primary":{"windowDurationMins":300,"usedPercent":99,"resetsAt":500}});
        assert!(parse("codex", &short, 100).is_none());
    }

    #[test]
    fn quota_muse_preserves_measurement_time_and_rejects_bad_data() {
        let mut data = json!({"allowance":{"asOfMs":90000,"weekly":{"usedPercent":95.5,"resetsAtMs":4000000}}});
        assert_eq!(
            parse("muse", &data, 100).unwrap(),
            json!({"remaining":4.5,"observed":90,"reset":4000})
        );
        assert!(parse("muse", &data, 1000).is_none());
        data["allowance"]["weekly"]["usedPercent"] = json!(101);
        assert!(parse("muse", &data, 100).is_none());
        assert!(parse("grok", &data, 100).is_none());
    }
}
