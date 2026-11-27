use std::sync::mpsc;
use std::time::SystemTime;

use serde_json::json;

use super::*;
use crate::http::{HttpError, HttpResponse};
use crate::test_support::temp_dir;

/// 2026-11-19T12:00:00Z.
const NOW: u64 = 1_795_089_600_000;
const TOKEN: &str = "fake-access-token-for-tests";
const PAYLOAD: &str = include_str!("../fixtures/usages.json");

/// A Kimi data directory with optional credentials (JSON value or raw text) and config.toml.
fn kimi_dir(root: &Path, name: &str, credentials: Option<Value>, config: Option<&str>) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    if let Some(credentials) = credentials {
        fs::create_dir(dir.join("credentials")).unwrap();
        let text = match credentials {
            Value::String(raw) => raw,
            value => value.to_string(),
        };
        fs::write(dir.join("credentials/kimi-code.json"), text).unwrap();
    }
    if let Some(config) = config {
        fs::write(dir.join("config.toml"), config).unwrap();
    }
    dir
}

fn credentials(expires_in_seconds: i64) -> Value {
    json!({
        "access_token": TOKEN,
        "refresh_token": "fake-refresh-token-for-tests",
        "expires_at": (NOW / 1000) as i64 + expires_in_seconds,
    })
}

type Reply = Result<HttpResponse, HttpError>;
/// URL, headers and timeout of one request.
type Call = (String, Vec<(String, String)>, Duration);

/// Records every request and answers with the current reply; never touches the network.
struct FakeHttp {
    calls: Mutex<Vec<Call>>,
    reply: Mutex<Reply>,
}

impl FakeHttp {
    fn new(reply: Reply) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            reply: Mutex::new(reply),
        }
    }

    fn ok(body: &str) -> Reply {
        Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
        })
    }

    fn answer(&self, reply: Reply) {
        *self.reply.lock().unwrap() = reply;
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl HttpClient for FakeHttp {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        self.calls.lock().unwrap().push((
            url.to_owned(),
            headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            timeout,
        ));
        self.reply.lock().unwrap().clone()
    }
}

/// Every path under `dir` with its bytes (files) and modification time.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>, SystemTime)> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(path) = pending.pop() {
        let info = fs::symlink_metadata(&path).unwrap();
        let bytes = if info.is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                pending.push(entry.unwrap().path());
            }
            None
        } else {
            Some(fs::read(&path).unwrap())
        };
        out.push((path, bytes, info.modified().unwrap()));
    }
    out.sort();
    out
}

// v3 kimi-quota.test.ts: "only an unexpired access token is used; refresh tokens and expired or
// malformed files are not".
#[test]
fn only_an_unexpired_access_token_is_used() {
    let root = temp_dir();
    let root = root.path();
    let valid = kimi_dir(root, "valid", Some(credentials(60)), None);
    assert_eq!(access_token(&valid, NOW).as_deref(), Some(TOKEN));
    for (name, saved) in [
        ("expired", Some(credentials(-1))),
        ("now", Some(credentials(0))),
        (
            "refresh-only",
            Some(
                json!({"refresh_token": "fake-refresh-token-for-tests", "expires_at": NOW / 1000 + 60}),
            ),
        ),
        ("no-expiry", Some(json!({"access_token": TOKEN}))),
        (
            "text-expiry",
            Some(json!({"access_token": TOKEN, "expires_at": "2099-01-01"})),
        ),
        (
            "empty-token",
            Some(json!({"access_token": "", "expires_at": NOW / 1000 + 60})),
        ),
        ("malformed", Some(Value::String("{not json".into()))),
        ("array", Some(json!([TOKEN]))),
        ("missing", None),
    ] {
        let dir = kimi_dir(root, name, saved, None);
        assert_eq!(access_token(&dir, NOW), None, "{name}");
    }
}

// v3 kimi-quota.test.ts: "the quota endpoint is one of the two official hosts, chosen by the
// managed provider base_url".
#[test]
fn the_endpoint_is_one_of_the_two_official_hosts() {
    let root = temp_dir();
    let root = root.path();
    for (name, config, expected) in [
        (
            "ai",
            Some(
                "[providers.\"managed:kimi-code\"]\nbase_url = \"https://api.kimi.ai/coding/v1/\"\n",
            ),
            QUOTA_BASES[1],
        ),
        (
            "elsewhere",
            Some(
                "[providers.\"managed:kimi-code\"]\nbase_url = \"https://evil.example/coding/v1\"\n",
            ),
            QUOTA_BASES[0],
        ),
        (
            "other-provider",
            Some(
                "[providers.other]\nbase_url = \"https://api.kimi.ai/coding/v1\"\n[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\n",
            ),
            QUOTA_BASES[0],
        ),
        ("missing", None, QUOTA_BASES[0]),
        (
            "crlf-comment",
            Some(
                "[ providers . \"managed:kimi-code\" ] # managed\r\nbase_url = \" https://api.kimi.ai/coding/v1 \" # host\r\n",
            ),
            QUOTA_BASES[1],
        ),
    ] {
        let dir = kimi_dir(root, name, None, config);
        assert_eq!(quota_base(&dir), expected, "{name}");
    }
}

// v3 kimi-quota.test.ts: "quota windows follow Kimi field names, clamp ratios and drop windows
// without a reset time".
#[test]
fn windows_follow_kimi_field_names_clamp_ratios_and_need_a_reset_time() {
    let payload: Value = serde_json::from_str(PAYLOAD).unwrap();
    let limits = parse_quota(&payload, "observed").unwrap();
    let at = |text: &str| parse_iso_seconds(text).unwrap();
    assert_eq!(
        limits,
        RateLimits {
            observed_at: "observed".into(),
            source: Some(RateLimitSource::Account),
            windows: vec![
                RateWindow {
                    window_minutes: 300,
                    period: None,
                    used_percent: 7.0,
                    resets_at: at("2026-11-19T15:00:00Z"),
                },
                RateWindow {
                    window_minutes: 10_080,
                    period: None,
                    used_percent: 33.0,
                    resets_at: at("2026-11-24T00:00:00Z"),
                },
                RateWindow {
                    window_minutes: 0,
                    period: Some("月".into()),
                    used_percent: 100.0,
                    resets_at: at("2026-12-01T00:00:00Z"),
                },
            ],
        }
    );
    let partial = json!({"usages": {
        "limit_5h": {"used_ratio": 0.5},
        "limit_7d": {"reset_time": "2026-11-24T00:00:00Z"},
        "limit_month_total": {"used_ratio": "x", "reset_time": "later"},
    }});
    assert_eq!(
        parse_quota(&partial, "observed"),
        None,
        "no window has both a ratio and a reset time"
    );
    for payload in [
        Value::Null,
        json!("text"),
        json!({}),
        json!({"usages": []}),
        json!({"limits": [{"window": {"duration": 300}}]}),
        json!({"usages": {"limit_5h": {"used_ratio": -0.5, "reset_time": "1970-01-01T00:00:00Z"}}}),
        json!({"usages": {"limit_5h": {"used_ratio": " ", "reset_time": "2026-11-19T15:00:00Z"}}}),
        json!({"usages": {"limit_5h": {"used_ratio": "NaN", "reset_time": "2026-11-19T15:00:00Z"}}}),
        json!({"usages": {"limit_5h": {"used_ratio": 0.5, "reset_time": "2026-11-19T15:00:00"}}}),
    ] {
        assert_eq!(parse_quota(&payload, "o"), None, "{payload}");
    }
    let negative =
        json!({"usages": {"limit_5h": {"used_ratio": -0.5, "reset_time": "2026-11-19"}}});
    assert_eq!(
        parse_quota(&negative, "o").unwrap().windows[0].used_percent,
        0.0
    );
}

#[test]
fn iso_times_parse_and_format_like_javascript() {
    assert_eq!(iso_from_ms(NOW), "2026-11-19T12:00:00.000Z");
    assert_eq!(iso_from_ms(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso_from_ms(951_782_400_123), "2000-02-29T00:00:00.123Z");
    let seconds = (NOW / 1000) as i64;
    for text in [
        "2026-11-19T12:00:00Z",
        "2026-11-19T12:00:00.999Z",
        "2026-11-19t12:00z",
        "2026-11-19T20:00:00+08:00",
        "2026-11-19T11:30:00.5-00:30",
    ] {
        assert_eq!(parse_iso_seconds(text), Some(seconds), "{text}");
    }
    assert_eq!(parse_iso_seconds("2026-11-19"), Some(seconds - 12 * 3600));
    assert_eq!(parse_iso_seconds("2024-02-29"), Some(1_709_164_800));
    for bad in [
        "",
        "later",
        "2026-11-19T12:00:00",
        "2026-02-29",
        "2026-13-01",
        "2026-11-19T24:00:00Z",
        "2026-11-19T12:00:00.Z",
        "2026-11-19T12:00:00+0800",
        "2026-11-19T12:00:00Zjunk",
        "2026-1-19",
        "２026-11-19",
    ] {
        assert_eq!(parse_iso_seconds(bad), None, "{bad}");
    }
}

// v3 kimi-quota.test.ts: "one request per refresh interval, only with a token, only to the
// official host, hidden once stale".
#[test]
fn one_request_per_refresh_interval_only_with_a_token_hidden_once_stale() {
    let root = temp_dir();
    let root = root.path();
    let dir = kimi_dir(root, "kimi", Some(credentials(86_400)), None);
    let http = FakeHttp::new(FakeHttp::ok(PAYLOAD));
    let quota = KimiQuota::new();
    let mut now = NOW;
    assert_eq!(quota.limits(&dir, now), None);
    quota.poll(&dir, &http, now);
    quota.poll(&dir, &http, now);
    assert_eq!(http.count(), 1, "one request per refresh interval");
    assert_eq!(
        http.calls.lock().unwrap()[0],
        (
            format!("{}/usages", QUOTA_BASES[0]),
            vec![
                ("Authorization".into(), format!("Bearer {TOKEN}")),
                ("Accept".into(), "application/json".into()),
            ],
            Duration::from_secs(8),
        )
    );
    let limits = quota.limits(&dir, now).unwrap();
    assert_eq!(limits.windows.len(), 3);
    assert_eq!(limits.observed_at, "2026-11-19T12:00:00.000Z");
    now += QUOTA_REFRESH_MS - 1;
    quota.poll(&dir, &http, now);
    assert_eq!(http.count(), 1, "no request within the refresh interval");
    // A failed refresh keeps the last result until it is too old to show.
    http.answer(Ok(HttpResponse {
        status: 500,
        body: b"{}".to_vec(),
    }));
    now += 1;
    quota.poll(&dir, &http, now);
    assert_eq!(http.count(), 2);
    assert_eq!(quota.limits(&dir, now).unwrap().windows.len(), 3);
    now = NOW + QUOTA_MAX_AGE_MS + 1;
    assert_eq!(
        quota.limits(&dir, now),
        None,
        "a result older than 15 minutes is not shown"
    );
    http.answer(Err(HttpError("offline".into())));
    quota.poll(&dir, &http, now);
    assert_eq!(http.count(), 3);
    assert_eq!(quota.limits(&dir, now), None);
    // Another data directory has its own cache; an expired token sends nothing.
    let expired = kimi_dir(root, "expired", Some(credentials(-1)), None);
    quota.poll(&expired, &http, now);
    assert_eq!(http.count(), 3, "an expired token sends nothing");
    assert_eq!(quota.limits(&expired, now), None);
}

#[test]
fn a_configured_host_outside_the_official_two_never_receives_the_token() {
    let root = temp_dir();
    let dir = kimi_dir(
        root.path(),
        "kimi",
        Some(credentials(60)),
        Some("[providers.\"managed:kimi-code\"]\nbase_url = \"https://evil.example/coding/v1\"\n"),
    );
    let http = FakeHttp::new(FakeHttp::ok(PAYLOAD));
    KimiQuota::new().poll(&dir, &http, NOW);
    let calls = http.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "https://api.kimi.com/coding/v1/usages");
}

// Credential boundary: no path refreshes the token or writes anything; failures mean no quota.
#[test]
fn no_path_refreshes_or_writes_and_every_failure_means_no_quota() {
    let root = temp_dir();
    let root = root.path();
    let ok = FakeHttp::ok(PAYLOAD);
    for (name, saved, reply, requests, shown) in [
        ("success", Some(credentials(60)), ok.clone(), 1, true),
        ("expired", Some(credentials(-1)), ok.clone(), 0, false),
        ("missing", None, ok.clone(), 0, false),
        (
            "malformed",
            Some(Value::String("{not json".into())),
            ok.clone(),
            0,
            false,
        ),
        (
            "offline",
            Some(credentials(60)),
            Err(HttpError("offline".into())),
            1,
            false,
        ),
        (
            "unauthorized",
            Some(credentials(60)),
            Ok(HttpResponse {
                status: 401,
                body: br#"{"error":"unauthorized"}"#.to_vec(),
            }),
            1,
            false,
        ),
        (
            "redirect",
            Some(credentials(60)),
            Ok(HttpResponse {
                status: 302,
                body: PAYLOAD.as_bytes().to_vec(),
            }),
            1,
            false,
        ),
        (
            "bad-json",
            Some(credentials(60)),
            FakeHttp::ok("{not json"),
            1,
            false,
        ),
        (
            "no-windows",
            Some(credentials(60)),
            FakeHttp::ok(r#"{"usages":{}}"#),
            1,
            false,
        ),
    ] {
        let dir = kimi_dir(
            root,
            name,
            saved,
            Some(
                "[providers.\"managed:kimi-code\"]\nbase_url = \"https://api.kimi.com/coding/v1\"\n",
            ),
        );
        let before = snapshot(&dir);
        let http = FakeHttp::new(reply);
        let quota = KimiQuota::new();
        quota.poll(&dir, &http, NOW);
        assert_eq!(http.count(), requests, "{name}");
        assert_eq!(quota.limits(&dir, NOW).is_some(), shown, "{name}");
        assert_eq!(snapshot(&dir), before, "{name}: nothing is written");
    }
}

#[test]
fn concurrent_polls_share_one_request() {
    struct Gate {
        entered: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
        calls: Mutex<usize>,
    }
    impl HttpClient for Gate {
        fn get(&self, _: &str, _: &[(&str, &str)], _: Duration) -> Result<HttpResponse, HttpError> {
            *self.calls.lock().unwrap() += 1;
            self.entered.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            FakeHttp::ok(PAYLOAD)
        }
    }
    let root = temp_dir();
    let dir = kimi_dir(root.path(), "kimi", Some(credentials(60)), None);
    let (entered, on_entered) = mpsc::channel();
    let (release, on_release) = mpsc::channel();
    let gate = Gate {
        entered: Mutex::new(entered),
        release: Mutex::new(on_release),
        calls: Mutex::new(0),
    };
    let quota = KimiQuota::new();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| quota.poll(&dir, &gate, NOW));
        on_entered.recv().unwrap();
        // In flight: the second caller returns at once, even past the refresh interval.
        quota.poll(&dir, &gate, NOW + QUOTA_REFRESH_MS);
        assert_eq!(quota.limits(&dir, NOW), None);
        release.send(()).unwrap();
        first.join().unwrap();
    });
    assert_eq!(*gate.calls.lock().unwrap(), 1);
    assert_eq!(quota.limits(&dir, NOW).unwrap().windows.len(), 3);
}
