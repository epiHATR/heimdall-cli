//! The `heimdall` binary against a fake Heimdall server.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const KEY: &str = "hmd_abcdef12_secret";

#[derive(Clone, Debug)]
struct Request {
    method: String,
    url: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// Answers like the Heimdall API; records requests.
struct FakeServer {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    statuses: Arc<Mutex<VecDeque<&'static str>>>,
    limits: Arc<Mutex<Value>>,
}

const MB: u64 = 1024 * 1024;

/// What `GET /v1/limits` answers unless a test changes it: the server's defaults.
fn default_limits() -> Value {
    json!({
        "enabled": true, "max_file_bytes": 16 * MB, "max_files": 24, "max_capture_bytes": 100 * MB,
        "file_types": ["PNG", "JPEG", "WebP", "TIFF"],
        "tiers": {"free": {"files_per_hour": 60, "bytes_per_day": 10 * 1024 * MB}},
    })
}

impl FakeServer {
    fn start(upload_status: u16, upload_body: Option<Value>) -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}",
            server.server_addr().to_ip().unwrap().port()
        );
        let requests = Arc::new(Mutex::new(vec![]));
        let statuses = Arc::new(Mutex::new(VecDeque::from([
            "received",
            "processing",
            "published",
        ])));
        let limits = Arc::new(Mutex::new(default_limits()));
        let (log, queue, published) = (requests.clone(), statuses.clone(), limits.clone());
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = vec![];
                req.as_reader().read_to_end(&mut body).unwrap();
                let headers: HashMap<String, String> = req
                    .headers()
                    .iter()
                    .map(|h| {
                        (
                            h.field.as_str().as_str().to_ascii_lowercase(),
                            h.value.as_str().to_owned(),
                        )
                    })
                    .collect();
                let r = Request {
                    method: req.method().as_str().to_owned(),
                    url: req.url().to_owned(),
                    headers,
                    body,
                };
                log.lock().unwrap().push(r.clone());
                let path = r.url.split('?').next().unwrap().to_owned();
                let (status, answer, retry) = if r.headers.get("x-api-key").map(String::as_str)
                    != Some(KEY)
                    && path != "/v1/satellites"
                    && path != "/v1/limits"
                {
                    (401, json!({"detail": "missing or invalid API key"}), false)
                } else if r.method == "POST" && path == "/v1/contributions" {
                    let body = upload_body.clone().unwrap_or(
                        json!({"id": "c-1", "status": "received", "status_url": "/v1/contributions/c-1"}),
                    );
                    (upload_status, body, true)
                } else if path == "/v1/contributions/c-1" {
                    let mut q = queue.lock().unwrap();
                    let status = if q.len() > 1 {
                        q.pop_front().unwrap()
                    } else {
                        q[0]
                    };
                    let answer = json!({
                        "id": "c-1", "status": status, "norad_id": 43823,
                        "captured_at": "2026-12-05T03:00:00Z", "created_at": "2026-12-05T03:05:00Z",
                        "error": if status == "rejected" { json!("disk not found") } else { Value::Null },
                        "files": [{"filename": "IR105.png", "band": "IR105"}],
                    });
                    (200, answer, false)
                } else if path == "/v1/contributions" {
                    (200, json!([]), false)
                } else if path == "/v1/satellites" {
                    let sats = json!([
                        {"norad_id": 41836, "name": "HIMAWARI-9", "sub_lon": 140.7, "instrument": "AHI",
                         "accepting_contributions": false},
                        {"norad_id": 43823, "name": "GEO-KOMPSAT-2A", "sub_lon": 128.3, "instrument": "AMI",
                         "accepting_contributions": true},
                    ]);
                    (200, sats, false)
                } else if path == "/v1/limits" && !published.lock().unwrap().is_null() {
                    (200, published.lock().unwrap().clone(), false)
                } else if path == "/v1/me" {
                    let me = json!({
                        "display_name": "Test Station", "email": "station@example.org", "role": "contributor",
                        "tier": "free", "keys": [{"id": "k-1", "revoked_at": null}],
                    });
                    (200, me, false)
                } else if path == "/v1/me/limits" {
                    let mine = json!({
                        "tier": "free", "unlimited": false, "files_per_hour": 60,
                        "bytes_per_day": 10 * 1024 * MB, "files_this_hour": 12, "bytes_today": 30 * MB,
                        "hour_resets_in_s": 1500, "day_resets_in_s": 40000, "max_file_bytes": 16 * MB,
                        "max_files": 24, "max_capture_bytes": 100 * MB,
                        "file_types": ["PNG", "JPEG", "WebP", "TIFF"],
                    });
                    (200, mine, false)
                } else {
                    (404, json!({"detail": "not found"}), false)
                };
                let mut resp = tiny_http::Response::from_string(answer.to_string())
                    .with_status_code(status)
                    .with_header(
                        "Content-Type: application/json"
                            .parse::<tiny_http::Header>()
                            .unwrap(),
                    );
                if retry {
                    resp.add_header("Retry-After: 1200".parse::<tiny_http::Header>().unwrap());
                }
                let _ = req.respond(resp);
            }
        });
        FakeServer {
            url,
            requests,
            statuses,
            limits,
        }
    }

    /// Change what `GET /v1/limits` answers (Null: answer 404, like a server before 0.2.5).
    fn set_limits(&self, limits: Value) {
        *self.limits.lock().unwrap() = limits;
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    fn set_statuses(&self, statuses: &[&'static str]) {
        *self.statuses.lock().unwrap() = statuses.iter().copied().collect();
    }
}

/// A working folder with two channel images, a private config path and a fake home.
struct Station {
    dir: tempfile::TempDir,
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Station {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("IR105.png"), b"\x89PNG ir").unwrap();
        fs::write(dir.path().join("VI006.png"), b"\x89PNG vis").unwrap();
        fs::create_dir(dir.path().join("home")).unwrap();
        Station { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn command(&self, server: Option<&FakeServer>, argv: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_heimdall"));
        cmd.args(argv)
            .current_dir(self.path())
            .env("HOME", self.path().join("home"))
            .env("HEIMDALL_CONFIG", self.path().join("config.json"))
            .env_remove("HEIMDALL_API_KEY")
            .env_remove("XDG_CONFIG_HOME")
            .env(
                "HEIMDALL_API_URL",
                server.map_or("http://127.0.0.1:9".to_owned(), |s| s.url.clone()),
            );
        cmd
    }

    fn run_cmd(mut cmd: Command) -> Run {
        let out = cmd.output().unwrap();
        Run {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn run(&self, server: &FakeServer, argv: &[&str]) -> Run {
        Self::run_cmd(self.command(Some(server), argv))
    }
}

/// Form fields by name: each part's filename and content.
type Parts = HashMap<String, Vec<(Option<String>, Vec<u8>)>>;

/// The parts of a multipart/form-data body.
fn multipart(req: &Request) -> Parts {
    let ctype = &req.headers["content-type"];
    let boundary = ctype.split("boundary=").nth(1).unwrap();
    let delimiter = format!("--{boundary}").into_bytes();
    let body = &req.body;
    let mut starts = vec![];
    let mut i = 0;
    while i + delimiter.len() <= body.len() {
        if body[i..].starts_with(&delimiter) {
            starts.push(i);
            i += delimiter.len();
        } else {
            i += 1;
        }
    }
    let mut parts = Parts::new();
    for pair in starts.windows(2) {
        let part = &body[pair[0] + delimiter.len() + 2..pair[1] - 2]; // skip "\r\n" after it, before the next
        let split = part.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&part[..split]);
        let field = |key: &str| {
            head.split(&format!("{key}=\""))
                .nth(1)
                .map(|rest| rest.split('"').next().unwrap().to_owned())
        };
        parts
            .entry(field("name").unwrap())
            .or_default()
            .push((field("filename"), part[split + 4..].to_vec()));
    }
    parts
}

fn metadata_of(req: &Request) -> Value {
    serde_json::from_slice(&multipart(req)["metadata"][0].1).unwrap()
}

const UPLOAD: [&str; 9] = [
    "upload",
    "--apikey",
    KEY,
    "--sat-norad",
    "43823",
    "--captured-at",
    "2026-12-05T03:00Z",
    "IR105.png",
    "VI006.png",
];

fn with(extra: &[&str]) -> Vec<&'static str> {
    let extra: Vec<&'static str> = extra.iter().map(|s| &*s.to_string().leak()).collect();
    [&UPLOAD[..], &extra].concat()
}

#[test]
fn upload_sends_metadata_and_files() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(&srv, &UPLOAD);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let posts: Vec<Request> = srv
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(posts.len(), 1);
    let req = &posts[0];
    assert_eq!(req.url, "/v1/contributions");
    assert_eq!(
        req.headers["content-length"].parse::<usize>().unwrap(),
        req.body.len()
    );
    assert!(req.headers["user-agent"].starts_with("heimdall-cli/"));
    let meta = metadata_of(req);
    assert_eq!(meta["satellite"], json!({"norad_id": 43823}));
    assert_eq!(meta["channels"][0]["band"], "IR105");
    assert_eq!(meta["channels"][1]["band"], "VI006");
    let files = &multipart(req)["files"];
    assert_eq!(
        files,
        &vec![
            (Some("IR105.png".to_owned()), b"\x89PNG ir".to_vec()),
            (Some("VI006.png".to_owned()), b"\x89PNG vis".to_vec())
        ]
    );
    assert!(r.stdout.contains("Accepted: c-1"), "{}", r.stdout);
}

#[test]
fn large_files_stream_with_the_right_length() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let big: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(st.path().join("IR105.png"), &big).unwrap();
    assert_eq!(st.run(&srv, &UPLOAD).code, 0);
    let req = srv
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    assert_eq!(multipart(&req)["files"][0].1, big);
}

#[test]
fn upload_wait_reports_outcome() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(&srv, &with(&["--wait", "--poll", "0"]));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(
        r.stdout.contains("queued")
            && r.stdout.contains("processing")
            && r.stdout.contains("Published")
    );
}

#[test]
fn upload_wait_rejected_exits_1() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    srv.set_statuses(&["rejected"]);
    let r = st.run(&srv, &with(&["--wait", "--poll", "0"]));
    assert_eq!(r.code, 1);
    assert!(
        r.stdout.contains("Rejected: disk not found"),
        "{}",
        r.stdout
    );
}

#[test]
fn flagged_exits_3() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    srv.set_statuses(&["flagged"]);
    assert_eq!(st.run(&srv, &with(&["--wait", "--poll", "0"])).code, 3);
}

#[test]
fn dry_run_sends_nothing() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(&srv, &with(&["--dry-run"]));
    assert_eq!(r.code, 0);
    // At most the limits and satellite lookups.
    assert!(srv.requests().iter().all(|r| r.method == "GET"));
    assert!(r.stdout.contains("\"norad_id\": 43823"));
}

#[test]
fn dry_run_json_is_the_plan() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(&srv, &with(&["--dry-run", "--json"]));
    // Only the limits lookup: --json skips the satellite one.
    let urls: Vec<String> = srv.requests().into_iter().map(|r| r.url).collect();
    assert_eq!(urls, ["/v1/limits"]);
    let plan: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(plan["satellite_source"], "--sat-norad");
    assert_eq!(
        plan["files"][0],
        json!({"name": "IR105.png", "path": "IR105.png", "bytes": 7})
    );
}

#[test]
fn upload_names_the_satellite_and_where_it_came_from() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(&srv, &with(&["--dry-run"]));
    assert!(
        r.stdout
            .contains("Satellite: GEO-KOMPSAT-2A (NORAD 43823, 128.3°E)"),
        "{}",
        r.stdout
    );
    assert!(r.stdout.contains("from --sat-norad"));
    let argv: Vec<&str> = with(&["--dry-run"])
        .into_iter()
        .map(|a| if a == "43823" { "41836" } else { a })
        .collect();
    let r = st.run(&srv, &argv);
    assert!(
        r.stdout
            .contains("HIMAWARI-9 (NORAD 41836, 140.7°E) · closed to uploads on this server")
    );
}

#[test]
fn bad_key_message() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let argv: Vec<&str> = UPLOAD
        .iter()
        .map(|a| if *a == KEY { "hmd_wrong123_x" } else { a })
        .collect();
    let r = st.run(&srv, &argv);
    assert_eq!(r.code, 1);
    assert!(
        r.stderr.contains("didn't accept the API key"),
        "{}",
        r.stderr
    );
}

#[test]
fn rate_limit_message() {
    let srv = FakeServer::start(
        429,
        Some(json!({"detail": "upload limit of 60/hour reached"})),
    );
    let r = Station::new().run(&srv, &UPLOAD);
    assert_eq!(r.code, 1);
    assert!(
        r.stderr
            .contains("upload limit of 60/hour reached (try again in 21 min)"),
        "{}",
        r.stderr
    );
}

#[test]
fn json_errors_are_machine_readable() {
    let srv = FakeServer::start(
        429,
        Some(json!({"detail": "upload limit of 60/hour reached"})),
    );
    let r = Station::new().run(&srv, &with(&["--json"]));
    assert_eq!(r.code, 1);
    let body: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(
        body,
        json!({"error": "upload limit of 60/hour reached", "kind": "http", "http_status": 429, "retry_after": 1200})
    );
}

#[test]
fn unreachable_server_is_a_network_error() {
    let st = Station::new();
    let r = Station::run_cmd(st.command(None, &with(&["--json"])));
    assert_eq!(r.code, 1);
    let body: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(body["kind"], "network");
    assert_eq!(body["http_status"], Value::Null);
    assert!(
        r.stderr.contains("can't reach http://127.0.0.1:9"),
        "{}",
        r.stderr
    );
}

#[test]
fn usage_errors_exit_2_with_json() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(
        &srv,
        &[
            "upload",
            "--sat",
            "43823",
            "--captured-at",
            "2026-12-05T03:00Z",
            "IR105.png",
        ],
    );
    assert_eq!(r.code, 2);
    assert!(r.stderr.contains("no API key"));
    let r = st.run(
        &srv,
        &[
            "upload",
            "--apikey",
            KEY,
            "--sat",
            "43823",
            "IR105.png",
            "--json",
        ],
    );
    assert_eq!(r.code, 2);
    let body: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(body["kind"], "usage");
    assert_eq!(st.run(&srv, &["upload", "--bit-depth", "7"]).code, 2); // bad option values too
    assert_eq!(st.run(&srv, &[]).code, 2); // no command: help
}

#[test]
fn version() {
    let r = Station::new().run(&FakeServer::start(202, None), &["--version"]);
    assert_eq!(r.code, 0);
    assert_eq!(
        r.stdout.trim(),
        format!("heimdall-cli {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn satellites_lists_open_ones_without_a_key() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(&srv, &["satellites"]);
    assert_eq!(r.code, 0);
    assert!(r.stdout.contains("GEO-KOMPSAT-2A") && !r.stdout.contains("HIMAWARI-9"));
    let r = st.run(&srv, &["satellites", "--all", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(&r.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn status_and_list() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    srv.set_statuses(&["rejected"]);
    let r = st.run(&srv, &["status", "c-1", "--apikey", KEY]);
    assert_eq!(r.code, 1);
    assert!(
        r.stdout.contains("Files:      IR105.png (IR105)")
            && r.stdout.contains("Note:       disk not found")
    );
    let r = st.run(
        &srv,
        &[
            "list", "--apikey", KEY, "--status", "rejected", "--limit", "5",
        ],
    );
    assert_eq!(r.code, 0);
    assert!(r.stdout.contains("No uploads yet."));
    assert!(
        srv.requests().last().unwrap().url.contains("limit=5")
            && srv
                .requests()
                .last()
                .unwrap()
                .url
                .contains("status=rejected")
    );
}

#[test]
fn env_key_is_used() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let mut cmd = st.command(Some(&srv), &["status", "c-1"]);
    cmd.env("HEIMDALL_API_KEY", KEY);
    assert_eq!(Station::run_cmd(cmd).code, 0);
}

#[test]
fn configure_saves_key_privately_and_defaults_apply() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    #[rustfmt::skip]
    let r = st.run(&srv, &[
        "configure", "--api-key", KEY, "--api-url", &format!("{}/", srv.url),
        "--default", "station_lat=21.0", "--default", "station_lon=105.8", "--default", "sdr=RTL-SDR v4",
    ]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let path = st.path().join("config.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["api_key"], KEY);
    assert_eq!(saved["defaults"]["station_lat"], 21.0);
    assert!(!r.stdout.contains("secret")); // the key is masked on screen

    // No --apikey needed now, and the station defaults are filled in.
    let r = st.run(
        &srv,
        &[
            "upload",
            "--sat",
            "43823",
            "--captured-at",
            "2026-12-05T03:00Z",
            "IR105.png",
        ],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    let meta = metadata_of(srv.requests().last().unwrap());
    assert_eq!(meta["station"], json!({"lat": 21.0, "lon": 105.8}));
    assert_eq!(meta["reception"], json!({"sdr": "RTL-SDR v4"}));

    assert_eq!(
        st.run(&srv, &["configure", "--default", "nonsense=1"]).code,
        2
    );
    assert_eq!(
        st.run(&srv, &["configure", "--default", "station_lat=north"])
            .code,
        2
    );
    let r = st.run(&srv, &["configure", "--unset", "sdr", "--json"]);
    let shown: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(shown["api_key"], "hmd_abcdef12_…");
    assert!(shown["defaults"].get("sdr").is_none());
}

/// Without $HEIMDALL_CONFIG: .heimdall/config.json here, else ~/.heimdall/config.json.
fn without_env(st: &Station, srv: &FakeServer, argv: &[&str], cwd: &Path) -> Run {
    let mut cmd = st.command(Some(srv), argv);
    cmd.env_remove("HEIMDALL_CONFIG").current_dir(cwd);
    Station::run_cmd(cmd)
}

fn write_config(path: PathBuf, key: &str, sdr: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({"api_key": key, "defaults": {"sdr": sdr}}).to_string(),
    )
    .unwrap();
}

#[test]
fn config_lives_in_home_and_the_current_folder_wins() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let home = st.path().join("home");
    let upload = [
        "upload",
        "--sat",
        "43823",
        "--captured-at",
        "2026-12-05T03:00Z",
        "IR105.png",
    ];

    write_config(home.join(".heimdall/config.json"), KEY, "home sdr");
    assert_eq!(without_env(&st, &srv, &upload, st.path()).code, 0);
    assert_eq!(
        metadata_of(srv.requests().last().unwrap())["reception"]["sdr"],
        "home sdr"
    );

    write_config(st.path().join(".heimdall/config.json"), KEY, "local sdr");
    assert_eq!(without_env(&st, &srv, &upload, st.path()).code, 0);
    assert_eq!(
        metadata_of(srv.requests().last().unwrap())["reception"]["sdr"],
        "local sdr"
    );

    // $HEIMDALL_CONFIG still beats both (client-job and satdump-client rely on it).
    let r = st.run(&srv, &upload);
    assert_eq!(r.code, 2);
    assert!(r.stderr.contains("no API key"));
}

#[test]
fn configure_writes_home_or_local() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let home = st.path().join("home");
    let r = without_env(&st, &srv, &["configure", "--api-key", KEY], st.path());
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(home.join(".heimdall/config.json").is_file());
    assert!(r.stdout.contains(".heimdall/config.json"));

    // --local starts from the settings in use, so the folder's file has the key too.
    let r = without_env(
        &st,
        &srv,
        &["configure", "--local", "--default", "sdr=local"],
        st.path(),
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    let local: Value =
        serde_json::from_str(&fs::read_to_string(st.path().join(".heimdall/config.json")).unwrap())
            .unwrap();
    assert_eq!(local, json!({"api_key": KEY, "defaults": {"sdr": "local"}}));
    let home_cfg: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".heimdall/config.json")).unwrap())
            .unwrap();
    assert_eq!(home_cfg, json!({"api_key": KEY}));
}

#[test]
fn the_old_config_location_is_still_read_and_moves_home() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let home = st.path().join("home");
    write_config(home.join(".config/heimdall/config.json"), KEY, "old sdr");
    let upload = [
        "upload",
        "--sat",
        "43823",
        "--captured-at",
        "2026-12-05T03:00Z",
        "IR105.png",
    ];
    assert_eq!(without_env(&st, &srv, &upload, st.path()).code, 0);
    assert_eq!(
        metadata_of(srv.requests().last().unwrap())["reception"]["sdr"],
        "old sdr"
    );
    assert_eq!(
        without_env(&st, &srv, &["configure", "--default", "sdr=new"], st.path()).code,
        0
    );
    let moved: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".heimdall/config.json")).unwrap())
            .unwrap();
    assert_eq!(moved, json!({"api_key": KEY, "defaults": {"sdr": "new"}}));
}

#[test]
fn folder_satellite_beats_the_saved_default() {
    use ciborium::Value as Cbor;
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    fs::write(
        st.path().join("config.json"),
        r#"{"defaults": {"sat_norad": 99999}}"#,
    )
    .unwrap();
    let scan = st.path().join("scan");
    fs::create_dir(&scan).unwrap();
    let text = |s: &str| Cbor::Text(s.into());
    let product = Cbor::Map(vec![
        (text("product_source"), text("GK-2A")),
        (text("product_timestamp"), Cbor::Integer(1796568006.into())),
        (
            text("images"),
            Cbor::Array(vec![Cbor::Map(vec![
                (text("file"), text("IR105.png")),
                (text("name"), text("IR105")),
            ])]),
        ),
    ]);
    let mut bytes = vec![];
    ciborium::into_writer(&product, &mut bytes).unwrap();
    fs::write(scan.join("product.cbor"), bytes).unwrap();
    fs::write(scan.join("IR105.png"), b"\x89PNG ir").unwrap();
    let r = st.run(
        &srv,
        &["upload", "--satdump", "scan", "--dry-run", "--json"],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    let plan: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(plan["metadata"]["satellite"], json!({"norad_id": 43823}));
    assert_eq!(plan["satellite_source"], "SatDump product.cbor (GK-2A)");
    assert_eq!(plan["files"][0]["path"], "scan/IR105.png");
}

// ------------------------------------------------------------------------------------------- SatDump folders

/// A scan folder as SatDump writes it: `product.cbor` (satellite, time, one channel) and the image.
fn satdump_scan(folder: &Path, timestamp: i64, image: &[u8]) {
    use ciborium::Value as Cbor;
    fs::create_dir_all(folder).unwrap();
    let text = |s: &str| Cbor::Text(s.into());
    let product = Cbor::Map(vec![
        (text("product_source"), text("GK-2A")),
        (text("product_timestamp"), Cbor::Integer(timestamp.into())),
        (
            text("images"),
            Cbor::Array(vec![Cbor::Map(vec![
                (text("file"), text("IR105.png")),
                (text("name"), text("IR105")),
            ])]),
        ),
    ]);
    let mut bytes = vec![];
    ciborium::into_writer(&product, &mut bytes).unwrap();
    fs::write(folder.join("product.cbor"), bytes).unwrap();
    fs::write(folder.join("IR105.png"), image).unwrap();
}

/// A live-output folder with two passes: three scans, one of them recorded by both (fuller in pass 2).
fn live_output(root: &Path) -> PathBuf {
    let live = root.join("live_output");
    let pass1 = live.join("2026-12-06_14-33_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A");
    let pass2 = live.join("2026-12-06_14-48_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A");
    satdump_scan(
        &pass1.join("2026-12-06_14-40-06"),
        1796568006,
        b"\x89PNG one",
    );
    satdump_scan(&pass1.join("2026-12-06_14-50-06"), 1796568606, b"\x89PNG");
    satdump_scan(
        &pass2.join("2026-12-06_14-50-06"),
        1796568606,
        b"\x89PNG two, fuller",
    );
    satdump_scan(
        &pass2.join("2026-12-06_15-00-06"),
        1796569206,
        b"\x89PNG three",
    );
    live
}

fn in_folder(st: &Station, srv: &FakeServer, cwd: &Path, argv: &[&str]) -> Run {
    let mut cmd = st.command(Some(srv), argv);
    cmd.current_dir(cwd);
    Station::run_cmd(cmd)
}

#[test]
fn upload_defaults_to_the_scan_in_the_current_folder() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let scan = st.path().join("scan");
    satdump_scan(&scan, 1796568006, b"\x89PNG ir");
    let r = in_folder(&st, &srv, &scan, &["upload", "--dry-run", "--json"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let plan: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(plan["metadata"]["satellite"], json!({"norad_id": 43823}));
    assert_eq!(plan["metadata"]["captured_at"], "2026-12-06T14:40:06Z");
    assert_eq!(plan["files"][0]["path"], "IR105.png");

    // And it uploads it, no flags needed.
    let r = in_folder(&st, &srv, &scan, &["upload", "--apikey", KEY]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let req = srv
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    assert_eq!(multipart(&req)["files"][0].1, b"\x89PNG ir");
}

#[test]
fn a_single_scan_found_below_uploads_as_before() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let deep = st.path().join("live/pass/IMAGES/GK-2A/2026-12-06_14-40-06");
    satdump_scan(&deep, 1796568006, b"\x89PNG ir");
    let r = st.run(
        &srv,
        &["upload", "--satdump", "live", "--dry-run", "--json"],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    let plan: Value = serde_json::from_str(&r.stdout).unwrap(); // one object, not a list
    assert_eq!(
        plan["files"][0]["path"],
        "live/pass/IMAGES/GK-2A/2026-12-06_14-40-06/IR105.png"
    );
    assert_eq!(plan["satellite_source"], "SatDump product.cbor (GK-2A)");
}

#[test]
fn several_scans_are_each_uploaded_newest_first() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let live = live_output(st.path());

    let r = in_folder(&st, &srv, &live, &["upload", "--dry-run", "--json"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let plans: Value = serde_json::from_str(&r.stdout).unwrap();
    let folders: Vec<&str> = plans
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["folder"].as_str().unwrap())
        .collect();
    assert_eq!(
        folders,
        [
            "2026-12-06_14-48_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A/2026-12-06_15-00-06",
            "2026-12-06_14-48_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A/2026-12-06_14-50-06", // the fuller copy
            "2026-12-06_14-33_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A/2026-12-06_14-40-06",
        ]
    );
    assert_eq!(plans[0]["exit_code"], 0);
    assert_eq!(
        plans[0]["result"]["metadata"]["captured_at"],
        "2026-12-06T15:00:06Z"
    );

    let r = st.run(
        &srv,
        &["upload", "--satdump", "live_output", "--apikey", KEY],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(
        r.stdout
            .contains("Found 3 SatDump scans in live_output (1 duplicate copy of a scan left out)"),
        "{}",
        r.stdout
    );
    assert!(
        r.stdout.contains("[1/3] live_output/2026-12-06_14-48"),
        "{}",
        r.stdout
    );
    assert!(
        r.stdout
            .contains("Done: 3 accepted, 0 held for review, 0 failed, of 3."),
        "{}",
        r.stdout
    );
    let sent: Vec<Vec<u8>> = srv
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| multipart(&r)["files"][0].1.clone())
        .collect();
    assert_eq!(
        sent,
        [
            b"\x89PNG three".to_vec(),
            b"\x89PNG two, fuller".to_vec(),
            b"\x89PNG one".to_vec()
        ]
    );
}

#[test]
fn a_refused_key_stops_the_batch() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    live_output(st.path());
    let r = st.run(
        &srv,
        &[
            "upload",
            "--satdump",
            "live_output",
            "--apikey",
            "hmd_wrong123_x",
            "--json",
        ],
    );
    assert_eq!(r.code, 1);
    assert_eq!(
        srv.requests().iter().filter(|r| r.method == "POST").count(),
        1
    );
    let results: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(results.as_array().unwrap().len(), 1);
    assert_eq!(results[0]["error"]["http_status"], 401);
}

#[test]
fn one_capture_flags_dont_go_with_several_scans() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    live_output(st.path());
    let r = st.run(
        &srv,
        &[
            "upload",
            "--satdump",
            "live_output",
            "--captured-at",
            "2026-12-05T03:00Z",
        ],
    );
    assert_eq!(r.code, 2);
    assert!(
        r.stderr
            .contains("--captured-at describe one capture, but live_output holds 3 SatDump scans"),
        "{}",
        r.stderr
    );
}

#[test]
fn nothing_to_upload_here() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let empty = st.path().join("empty");
    fs::create_dir(&empty).unwrap();
    let r = in_folder(&st, &srv, &empty, &["upload", "--apikey", KEY]);
    assert_eq!(r.code, 2);
    assert!(
        r.stderr
            .contains("nothing to upload: no SatDump scan (product.cbor) in this folder"),
        "{}",
        r.stderr
    );
    let r = st.run(&srv, &["upload", "--satdump", "empty"]);
    assert_eq!(r.code, 2);
    assert!(
        r.stderr
            .contains("no product.cbor in empty or 5 levels below it"),
        "{}",
        r.stderr
    );
}

#[test]
fn logout_removes_the_settings_in_use() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let home = st.path().join("home");
    write_config(home.join(".heimdall/config.json"), KEY, "home sdr");
    write_config(st.path().join(".heimdall/config.json"), KEY, "local sdr");

    // The folder's file goes first, and its emptied .heimdall folder with it; the home file takes over.
    let r = without_env(&st, &srv, &["logout"], st.path());
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(!st.path().join(".heimdall").exists());
    assert!(home.join(".heimdall/config.json").is_file());
    assert!(r.stdout.contains("Settings now come from"), "{}", r.stdout);

    let r = without_env(&st, &srv, &["logout", "--json"], st.path());
    let data: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(data["removed"].as_array().unwrap().len(), 1);
    assert!(data["config_in_use"].is_null());
    assert!(!home.join(".heimdall").exists());

    // Logged out: commands that need a key say so, and the key logs in again.
    let r = without_env(&st, &srv, &["whoami"], st.path());
    assert_eq!(r.code, 2);
    assert!(r.stderr.contains("no API key"));
    let r = without_env(&st, &srv, &["logout"], st.path());
    assert_eq!(r.code, 0);
    assert!(r.stdout.contains("Not logged in"));
    assert_eq!(
        without_env(&st, &srv, &["configure", "--api-key", KEY], st.path()).code,
        0
    );
    assert!(home.join(".heimdall/config.json").is_file());
    assert!(srv.requests().is_empty(), "logout never calls the server");
}

#[test]
fn logout_all_removes_every_config_file_even_a_broken_one() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let home = st.path().join("home");
    write_config(home.join(".heimdall/config.json"), KEY, "home");
    write_config(home.join(".config/heimdall/config.json"), KEY, "old");
    fs::create_dir_all(st.path().join(".heimdall")).unwrap();
    fs::write(st.path().join(".heimdall/config.json"), "{ not json").unwrap();
    fs::write(st.path().join(".heimdall/notes.txt"), "mine").unwrap();

    let r = without_env(&st, &srv, &["logout", "--all", "--json"], st.path());
    assert_eq!(r.code, 0, "{}", r.stderr);
    let data: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(data["removed"].as_array().unwrap().len(), 3);
    assert!(!home.join(".heimdall").exists());
    assert!(!home.join(".config/heimdall").exists());
    assert!(
        home.join(".config").is_dir(),
        "only heimdall's own folders go"
    );
    // A folder holding something else stays.
    assert!(st.path().join(".heimdall/notes.txt").is_file());
    assert!(!st.path().join(".heimdall/config.json").exists());
}

#[test]
fn logout_tells_of_a_key_left_in_the_environment() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let mut cmd = st.command(Some(&srv), &["logout"]);
    cmd.env("HEIMDALL_API_KEY", KEY);
    let r = Station::run_cmd(cmd);
    assert_eq!(r.code, 0);
    assert!(
        r.stdout.contains("HEIMDALL_API_KEY is still set"),
        "{}",
        r.stdout
    );
}

#[test]
fn the_public_server_is_the_default() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let mut cmd = st.command(Some(&srv), &["configure"]);
    cmd.env_remove("HEIMDALL_API_URL");
    let r = Station::run_cmd(cmd);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(
        r.stdout
            .contains("Server:   https://api.geostationary.dev (default)"),
        "{}",
        r.stdout
    );
}

#[test]
fn a_file_over_the_servers_limit_is_refused_before_sending() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let mut limits = default_limits();
    limits["max_file_bytes"] = json!(7); // "\x89PNG vis" is 8 bytes, "\x89PNG ir" 7
    srv.set_limits(limits);
    let r = st.run(&srv, &UPLOAD);
    assert_eq!(r.code, 2, "{}", r.stdout);
    assert!(
        r.stderr
            .contains("'VI006.png' is 0.0 MB; the limit is 0 MB per file"),
        "{}",
        r.stderr
    );
    assert!(
        srv.requests().iter().all(|r| r.method == "GET"),
        "nothing is sent"
    );
    // A dry run says so too.
    assert_eq!(st.run(&srv, &with(&["--dry-run"])).code, 2);
}

#[test]
fn a_capture_over_the_servers_limits_is_refused_before_sending() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let mut limits = default_limits();
    limits["max_files"] = json!(1);
    srv.set_limits(limits);
    let r = st.run(&srv, &UPLOAD);
    assert_eq!(r.code, 2);
    assert!(
        r.stderr
            .contains("a capture can have at most 1 file (this one has 2)"),
        "{}",
        r.stderr
    );

    let mut limits = default_limits();
    limits["max_capture_bytes"] = json!(14); // the two files are 15 bytes
    srv.set_limits(limits);
    let r = st.run(&srv, &UPLOAD);
    assert_eq!(r.code, 2);
    assert!(
        r.stderr.contains("the limit is 0 MB per capture"),
        "{}",
        r.stderr
    );
    assert!(srv.requests().iter().all(|r| r.method == "GET"));
}

#[test]
fn an_older_server_without_limits_still_gets_the_upload() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    srv.set_limits(Value::Null);
    let r = st.run(&srv, &UPLOAD);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(
        srv.requests().iter().filter(|r| r.method == "POST").count(),
        1
    );
}

#[test]
fn whoami_shows_the_quota_and_upload_limits() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let r = st.run(&srv, &["whoami", "--apikey", KEY]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(
        r.stdout
            .contains("12 of 60 files this hour (resets in 25 min)"),
        "{}",
        r.stdout
    );
    assert!(
        r.stdout
            .contains("up to 16 MB per file, 24 files and 100 MB per capture"),
        "{}",
        r.stdout
    );
    let r = st.run(&srv, &["whoami", "--apikey", KEY, "--json"]);
    let me: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(me["limits"]["files_per_hour"], 60);
}

/// The names of the file parts of the upload a run sent.
fn sent_files(srv: &FakeServer) -> Vec<String> {
    let req = srv
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    multipart(&req)["files"]
        .iter()
        .map(|(name, _)| name.clone().unwrap())
        .collect()
}

#[test]
fn product_cbor_goes_along_when_the_server_takes_it() {
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let mut limits = default_limits();
    limits["product_file"] = json!(true);
    srv.set_limits(limits);
    let scan = st.path().join("scan");
    satdump_scan(&scan, 1796568006, b"\x89PNG ir");
    let r = in_folder(&st, &srv, &scan, &["upload", "--apikey", KEY]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(sent_files(&srv), ["IR105.png", "product.cbor"]);
    let req = srv
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    assert_eq!(metadata_of(&req)["product"], "product.cbor");
    let product = &multipart(&req)["files"][1].1;
    assert_eq!(product, &fs::read(scan.join("product.cbor")).unwrap());
}

#[test]
fn product_cbor_stays_home_for_older_servers_and_overridden_scans() {
    // A server that doesn't say it takes product.cbor.
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let scan = st.path().join("scan");
    satdump_scan(&scan, 1796568006, b"\x89PNG ir");
    assert_eq!(
        in_folder(&st, &srv, &scan, &["upload", "--apikey", KEY]).code,
        0
    );
    assert_eq!(sent_files(&srv), ["IR105.png"]);

    // A server that does, but the time is given by hand: the product would contradict the upload.
    let (srv, st) = (FakeServer::start(202, None), Station::new());
    let mut limits = default_limits();
    limits["product_file"] = json!(true);
    srv.set_limits(limits);
    let scan = st.path().join("scan");
    satdump_scan(&scan, 1796568006, b"\x89PNG ir");
    let argv = [
        "upload",
        "--apikey",
        KEY,
        "--captured-at",
        "2026-12-06T14:41:00Z",
    ];
    assert_eq!(in_folder(&st, &srv, &scan, &argv).code, 0);
    assert_eq!(sent_files(&srv), ["IR105.png"]);
}
