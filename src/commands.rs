//! The commands: what each prints, and its exit status.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{CommandFactory, FromArgMatches};
use serde_json::{Map, Value, json};

use crate::VERSION;
use crate::api::{Client, TERMINAL};
use crate::cli::{
    Cli, Command, Common, ConfigureArgs, ListArgs, LogoutArgs, SatellitesArgs, StatusArgs,
    UploadArgs, WhoamiArgs,
};
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::metadata::{Upload, build, tidy, truthy};
use crate::satdump;

pub const EXIT_OK: u8 = 0;
pub const EXIT_FAIL: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_FLAGGED: u8 = 3;

/// Upload options a station can preset with `heimdall configure --default KEY=VALUE`, and their type.
const DEFAULTABLE: [(&str, Kind); 16] = [
    ("antenna", Kind::Str),
    ("bit_depth", Kind::Int),
    ("decoder", Kind::Str),
    ("downlink", Kind::Str),
    ("frequency", Kind::Str),
    ("image_type", Kind::Str),
    ("license", Kind::Str),
    ("modulation", Kind::Str),
    ("polarity", Kind::Str),
    ("sample_rate", Kind::Str),
    ("sat_norad", Kind::Int),
    ("sdr", Kind::Str),
    ("station_lat", Kind::Float),
    ("station_lon", Kind::Float),
    ("station_name", Kind::Str),
    ("symbol_rate", Kind::Str),
];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Int,
    Float,
    Str,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Int => "int",
            Kind::Float => "float",
            Kind::Str => "str",
        }
    }

    /// A value typed on the command line, as it's saved.
    fn parse(self, text: &str) -> Option<Value> {
        match self {
            Kind::Int => text.parse::<i64>().ok().map(Value::from),
            Kind::Float => text
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(Value::from),
            Kind::Str => Some(Value::from(text)),
        }
    }
}

fn kind_of(key: &str) -> Option<Kind> {
    DEFAULTABLE
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, kind)| *kind)
}

fn status_text(status: &str) -> &str {
    match status {
        "received" => "queued",
        "flagged" => "held for review",
        other => other,
    }
}

// ------------------------------------------------------------------------------------------- output

/// A JSON value as Python's f-strings show it: strings bare, `None` for null.
fn show(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => "None".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn pretty(data: &Value) -> String {
    serde_json::to_string_pretty(data).expect("JSON")
}

fn out(json: bool, human: &str, data: &Value) {
    println!("{}", if json { pretty(data) } else { human.to_owned() });
}

fn say(text: &str) {
    println!("{text}");
    let _ = std::io::stdout().flush();
}

fn err(text: &str) {
    eprintln!("heimdall: {text}");
}

fn table(rows: &[Vec<String>], header: &[&str]) -> String {
    let len = |s: &str| s.chars().count();
    let widths: Vec<usize> = (0..header.len())
        .map(|i| {
            rows.iter()
                .map(|r| len(&r[i]))
                .chain([len(header[i])])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c}{}", " ".repeat(w - len(c))))
            .collect();
        padded.join("  ").trim_end().to_owned()
    };
    let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    let mut lines = vec![
        line(header.to_vec()),
        line(rule.iter().map(String::as_str).collect()),
    ];
    lines.extend(
        rows.iter()
            .map(|r| line(r.iter().map(String::as_str).collect())),
    );
    lines.join("\n")
}

fn fmt_lon(lon: f64) -> String {
    format!("{:.1}°{}", lon.abs(), if lon >= 0.0 { "E" } else { "W" })
}

fn short_time(iso: Option<&Value>) -> String {
    match iso.and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(s) => format!(
            "{}Z",
            s.replace('T', " ").chars().take(16).collect::<String>()
        ),
        None => "—".to_owned(),
    }
}

fn human_size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{n:.0} B")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.0;
    }
    unreachable!()
}

// ------------------------------------------------------------------------------------------- shared

fn client(common: &Common, cfg: &Config, need_key: bool) -> Result<Client> {
    let key = config::api_key(common.api_key.as_deref(), cfg);
    if need_key && key.is_none() {
        return Err(Error::usage(
            "no API key: pass --api-key, set HEIMDALL_API_KEY, or save it with `heimdall configure --api-key …` \
             (create one on your Heimdall account page)",
        ));
    }
    Ok(Client::new(
        &config::api_url(common.api_url.as_deref(), cfg),
        key,
    ))
}

/// Poll until processing finishes, printing each status change.
fn wait_for(api: &Client, json: bool, timeout: u64, poll: f64, id: &str) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut last: Option<String> = None;
    loop {
        let c = api.contribution(id)?;
        let status = str_of(&c, "status").to_owned();
        if last.as_deref() != Some(&status) && !json {
            say(&format!("  … {}", status_text(&status)));
            last = Some(status.clone());
        }
        if TERMINAL.contains(&status.as_str()) {
            return Ok(c);
        }
        if Instant::now() > deadline {
            return Err(Error::network(format!(
                "still {status} after {timeout} s; check later with `heimdall status {id}`"
            )));
        }
        std::thread::sleep(Duration::from_secs_f64(poll.max(0.0)));
    }
}

fn outcome(c: &Value) -> u8 {
    match str_of(c, "status") {
        "published" => EXIT_OK,
        "flagged" => EXIT_FLAGGED,
        "rejected" | "failed" => EXIT_FAIL,
        _ => EXIT_OK,
    }
}

fn describe_result(c: &Value) -> String {
    let error = c
        .get("error")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty());
    match str_of(c, "status") {
        "published" => "✓ Published: it's on the globe.".to_owned(),
        "flagged" => format!(
            "⚠ Held for review by an admin: {}",
            error.unwrap_or("it looked unusual")
        ),
        s @ ("rejected" | "failed") => {
            let capital = format!("{}{}", s[..1].to_uppercase(), &s[1..]);
            format!("✗ {capital}: {}", error.unwrap_or("no reason given"))
        }
        s => format!("Status: {}", status_text(s)),
    }
}

// ------------------------------------------------------------------------------------------- upload

/// Fill in a saved default, if the flag wasn't given. False when the flag was given.
fn apply_default(args: &mut UploadArgs, key: &str, value: &Value) -> Result<bool> {
    let kind = kind_of(key).expect("a defaultable key");
    let bad = || {
        Error::usage(format!(
            "the saved default {key} isn't a {}: fix it with `heimdall configure`",
            kind.name()
        ))
    };
    let as_str = || match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let as_int = || {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
    };
    let as_float = || {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
    };
    macro_rules! fill {
        ($field:expr, $get:expr) => {{
            if $field.is_some() {
                return Ok(false);
            }
            $field = Some($get().ok_or_else(bad)?);
        }};
    }
    match key {
        "sat_norad" => fill!(args.sat_norad, as_int),
        "bit_depth" => fill!(args.bit_depth, as_int),
        "station_lat" => fill!(args.station_lat, as_float),
        "station_lon" => fill!(args.station_lon, as_float),
        "license" => fill!(args.license, as_str),
        "image_type" => fill!(args.image_type, as_str),
        "polarity" => fill!(args.polarity, as_str),
        "downlink" => fill!(args.downlink, as_str),
        "frequency" => fill!(args.frequency, as_str),
        "sample_rate" => fill!(args.sample_rate, as_str),
        "symbol_rate" => fill!(args.symbol_rate, as_str),
        "modulation" => fill!(args.modulation, as_str),
        "decoder" => fill!(args.decoder, as_str),
        "sdr" => fill!(args.sdr, as_str),
        "antenna" => fill!(args.antenna, as_str),
        "station_name" => fill!(args.station_name, as_str),
        _ => unreachable!(),
    }
    Ok(true)
}

/// Where the upload's satellite came from, in words.
fn satellite_source(
    args: &UploadArgs,
    explicit: bool,
    folder_sat: Option<i64>,
    defaulted: &HashSet<String>,
) -> String {
    if explicit {
        return "--sat-norad".to_owned();
    }
    if folder_sat.is_some() {
        let name = args
            .satdump
            .as_deref()
            .and_then(|d| satdump::source_name(d).ok().flatten());
        return name.map_or("SatDump product.cbor".to_owned(), |n| {
            format!("SatDump product.cbor ({n})")
        });
    }
    if defaulted.contains("sat_norad") {
        return "your saved default (heimdall configure)".to_owned();
    }
    args.metadata
        .clone()
        .unwrap_or_else(|| "the metadata file".to_owned())
}

/// What the server says, fetched once per run: its satellite list and its upload limits (None: it can't
/// be had, e.g. no connection or an older server; the server still checks every upload itself).
#[derive(Default)]
struct Server {
    satellites: Option<Option<Vec<Value>>>,
    limits: Option<Option<Value>>,
}

impl Server {
    /// The server's record of the satellite, or None if it can't be had (unknown, or no connection).
    fn info(&mut self, common: &Common, cfg: &Config, norad: i64) -> Option<Value> {
        let list = self.satellites.get_or_insert_with(|| {
            let api = client(common, cfg, false).ok()?;
            api.satellites().ok()?.as_array().cloned()
        });
        list.as_ref()?
            .iter()
            .find(|s| s.get("norad_id").and_then(Value::as_i64) == Some(norad))
            .cloned()
    }

    /// The server's per-upload limits (`GET /v1/limits`).
    fn limits(&mut self, common: &Common, cfg: &Config) -> Option<Value> {
        self.limits
            .get_or_insert_with(|| client(common, cfg, false).ok()?.limits().ok())
            .clone()
    }
}

/// Send the scan's product.cbor along (the server keeps it as a record, and holds an upload it contradicts
/// for review) only when it describes the whole upload: a SatDump folder with no extra channel files, and
/// no satellite or time given that overrides the folder's.
fn product_describes_upload(args: &UploadArgs, explicit_sat: bool) -> bool {
    args.satdump.is_some()
        && args.files.is_empty()
        && args.channel.is_empty()
        && !explicit_sat
        && args.captured_at.is_none()
}

/// Servers since 0.2.5 say so in `GET /v1/limits`; older ones would refuse the extra file.
fn server_takes_product(limits: Option<Value>) -> bool {
    limits.is_some_and(|l| l.get("product_file").and_then(Value::as_bool) == Some(true))
}

/// Megabytes as the server writes them: "16", "0.5".
fn mb(bytes: u64) -> String {
    let n = bytes as f64 / (1024.0 * 1024.0);
    let rounded = (n * 10.0).round() / 10.0;
    format!("{rounded}")
}

/// Refuse, before sending, a capture the server would refuse for its size: no quota is used, nothing is
/// uploaded. Same rules and messages as the server's.
fn check_limits(
    limits: &Value,
    files: &[(String, PathBuf)],
    sizes: &[u64],
    total: u64,
) -> Result<()> {
    let limit = |key: &str| limits.get(key).and_then(Value::as_u64);
    if let Some(max) = limit("max_files") {
        if files.len() as u64 > max {
            let s = if max == 1 { "" } else { "s" };
            return Err(Error::usage(format!(
                "a capture can have at most {max} file{s} (this one has {})",
                files.len()
            )));
        }
    }
    if let Some(max) = limit("max_file_bytes") {
        if let Some(((name, _), size)) = files.iter().zip(sizes).find(|(_, size)| **size > max) {
            return Err(Error::usage(format!(
                "'{name}' is {:.1} MB; the limit is {} MB per file",
                *size as f64 / (1024.0 * 1024.0),
                mb(max)
            )));
        }
    }
    if let Some(max) = limit("max_capture_bytes") {
        if total > max {
            return Err(Error::usage(format!(
                "this capture is {:.1} MB; the limit is {} MB per capture",
                total as f64 / (1024.0 * 1024.0),
                mb(max)
            )));
        }
    }
    Ok(())
}

fn describe_target(
    upload: &Upload,
    norad: i64,
    source: &str,
    info: Option<&Value>,
    total: u64,
) -> String {
    let sat = match info {
        Some(info) => {
            let lon = info.get("sub_lon").and_then(Value::as_f64).unwrap_or(0.0);
            let mut sat = format!(
                "{} (NORAD {norad}, {})",
                show(info.get("name")),
                fmt_lon(lon)
            );
            let accepting = info.get("accepting_contributions");
            if accepting.is_some() && !truthy(accepting) {
                sat.push_str(" · closed to uploads on this server");
            }
            sat
        }
        None => format!("NORAD {norad} (not in this server's satellite list)"),
    };
    format!(
        "  Satellite: {sat}\n             from {source}\n  Captured:  {}\n  Files:     {}, {}",
        show(upload.metadata.get("captured_at")),
        upload.files.len(),
        human_size(total)
    )
}

/// One capture: build it, then show (--dry-run) or send it. Progress is printed as it happens (unless
/// --json); the result is returned for the caller to print.
fn upload_one(mut args: UploadArgs, cfg: &Config, server: &mut Server) -> Result<Outcome> {
    let json = args.common.json;
    let explicit_sat = args.sat_norad.is_some();
    let folder_sat = match &args.satdump {
        Some(dir) => satdump::identify(dir)?,
        None => None,
    };
    let mut defaulted = HashSet::new();
    if let Some(Value::Object(defaults)) = cfg.get("defaults") {
        for (key, value) in defaults {
            // The folder's satellite beats the saved default (a flag still wins).
            let from_folder = key == "sat_norad" && folder_sat.is_some();
            if kind_of(key).is_some() && !from_folder && apply_default(&mut args, key, value)? {
                defaulted.insert(key.clone());
            }
        }
    }
    if args.station_name.is_some() && args.station_lat.is_none() {
        return Err(Error::usage(
            "--station-name needs --station-lat and --station-lon",
        ));
    }
    let mut upload = build(&args)?;
    if product_describes_upload(&args, explicit_sat)
        && server_takes_product(server.limits(&args.common, cfg))
    {
        if let Some(dir) = &args.satdump {
            upload
                .files
                .push((satdump::PRODUCT.to_owned(), satdump::product_path(dir)?));
            upload
                .metadata
                .insert("product".into(), json!(satdump::PRODUCT));
        }
    }
    let mut sizes = vec![];
    for (_, path) in &upload.files {
        let meta = std::fs::metadata(path)
            .map_err(|e| Error::fatal(format!("heimdall: can't read {}: {e}", path.display())))?;
        sizes.push(meta.len());
    }
    let total = sizes.iter().sum();
    if let Some(limits) = server.limits(&args.common, cfg) {
        check_limits(&limits, &upload.files, &sizes, total)?;
    }
    let norad = upload.metadata["satellite"]
        .get("norad_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            Error::usage("the satellite needs a norad_id (a number, see `heimdall satellites`)")
        })?;
    let source = satellite_source(&args, explicit_sat, folder_sat, &defaulted);
    let info = if json {
        None
    } else {
        server.info(&args.common, cfg, norad)
    };

    if args.dry_run {
        let files: Vec<Value> = upload
            .files
            .iter()
            .zip(&sizes)
            .map(|((name, path), size)| json!({ "name": name, "path": path.display().to_string(), "bytes": size }))
            .collect();
        let mut human = format!(
            "Would upload (dry run, nothing sent):\n{}\n\n{}\n\nFiles:\n",
            describe_target(&upload, norad, &source, info.as_ref(), total),
            pretty(&Value::Object(upload.metadata.clone()))
        );
        let lines: Vec<String> = files
            .iter()
            .zip(&sizes)
            .map(|(f, size)| {
                format!(
                    "  {:<28} {:>9}  {}",
                    show(f.get("name")),
                    human_size(*size),
                    show(f.get("path"))
                )
            })
            .collect();
        human.push_str(&lines.join("\n"));
        let data =
            json!({ "metadata": upload.metadata, "files": files, "satellite_source": source });
        return Ok(Outcome {
            code: EXIT_OK,
            human,
            data,
        });
    }

    let api = client(&args.common, cfg, true)?;
    if !json {
        say(&format!(
            "Uploading:\n{}",
            describe_target(&upload, norad, &source, info.as_ref(), total)
        ));
    }
    let accepted = api.upload(&upload.metadata, &upload.files)?;
    let id = show(accepted.get("id"));
    if !args.wait {
        let human = format!("✓ Accepted: {id}\n  Follow it with: heimdall status {id} --wait");
        return Ok(Outcome {
            code: EXIT_OK,
            human,
            data: accepted,
        });
    }
    if !json {
        say(&format!("✓ Accepted: {id}"));
    }
    let done = wait_for(&api, json, args.timeout, args.poll, &id)?;
    Ok(Outcome {
        code: outcome(&done),
        human: describe_result(&done),
        data: done,
    })
}

/// What one upload printed at the end: its exit status, and the result as text and as JSON.
struct Outcome {
    code: u8,
    human: String,
    data: Value,
}

fn cmd_upload(mut args: UploadArgs, cfg: &Config) -> Result<u8> {
    let json = args.common.json;
    // Nothing named to upload: the SatDump scans in this folder and below.
    let implicit = args.satdump.is_none()
        && args.metadata.is_none()
        && args.files.is_empty()
        && args.channel.is_empty()
        && args.composite.is_empty();
    let root = match (&args.satdump, implicit) {
        (Some(dir), _) => dir.clone(),
        (None, true) => PathBuf::from("."),
        (None, false) => {
            let one = upload_one(args, cfg, &mut Server::default())?;
            out(json, &one.human, &one.data);
            return Ok(one.code);
        }
    };
    let (scans, duplicates) = satdump::find_scans(&root)?;
    let depth = satdump::SEARCH_DEPTH;
    match scans.len() {
        0 if implicit => Err(Error::usage(format!(
            "nothing to upload: no SatDump scan (product.cbor) in this folder or {depth} levels below it; \
             give channel image files, --composite FILE:MODE or --satdump DIR"
        ))),
        0 => Err(Error::usage(format!(
            "no product.cbor in {} or {depth} levels below it: give the folder of a SatDump scan",
            tidy(&root).display()
        ))),
        1 => {
            args.satdump = scans.into_iter().next();
            let one = upload_one(args, cfg, &mut Server::default())?;
            out(json, &one.human, &one.data);
            Ok(one.code)
        }
        _ => upload_scans(args, cfg, &root, scans, duplicates),
    }
}

/// Several SatDump scans: each its own capture, newest first. A scan that fails doesn't stop the others,
/// but a refused key, the upload limit or no connection does (they would fail the same way).
fn upload_scans(
    args: UploadArgs,
    cfg: &Config,
    root: &Path,
    scans: Vec<PathBuf>,
    duplicates: usize,
) -> Result<u8> {
    let json = args.common.json;
    let single: Vec<&str> = [
        (args.captured_at.is_some(), "--captured-at"),
        (args.scan_end.is_some(), "--scan-end"),
        (
            !args.files.is_empty() || !args.channel.is_empty(),
            "channel files",
        ),
        (!args.composite.is_empty(), "--composite"),
    ]
    .into_iter()
    .filter_map(|(given, what)| given.then_some(what))
    .collect();
    if !single.is_empty() {
        return Err(Error::usage(format!(
            "{} describe one capture, but {} holds {} SatDump scans: give the folder of one",
            single.join(", "),
            tidy(root).display(),
            scans.len()
        )));
    }

    let total = scans.len();
    if !json {
        let skipped = match duplicates {
            0 => String::new(),
            1 => " (1 duplicate copy of a scan left out)".to_owned(),
            n => format!(" ({n} duplicate copies of scans left out)"),
        };
        let what = if args.dry_run {
            "showing them (dry run, nothing sent)"
        } else {
            "uploading"
        };
        say(&format!(
            "Found {total} SatDump scans in {}{skipped}; {what}, newest first.",
            tidy(root).display()
        ));
    }
    let mut server = Server::default();
    let mut results = vec![];
    let (mut done, mut held, mut failed) = (0, 0, 0);
    for (i, folder) in scans.iter().enumerate() {
        if !json {
            say(&format!("\n[{}/{total}] {}", i + 1, folder.display()));
        }
        let mut one = args.clone();
        one.satdump = Some(folder.clone());
        let path = folder.display().to_string();
        match upload_one(one, cfg, &mut server) {
            Ok(result) => {
                if !json {
                    say(&result.human);
                }
                match result.code {
                    EXIT_OK => done += 1,
                    EXIT_FLAGGED => held += 1,
                    _ => failed += 1,
                }
                results.push(
                    json!({ "folder": path, "exit_code": result.code, "result": result.data }),
                );
            }
            Err(error) => {
                failed += 1;
                let (text, data) = describe_error(&error);
                if !json {
                    eprintln!("{text}");
                }
                let data =
                    data.unwrap_or_else(|| json!({ "error": error.to_string(), "kind": "local" }));
                results.push(json!({ "folder": path, "exit_code": EXIT_FAIL, "error": data }));
                let stop = matches!(
                    error,
                    Error::Api {
                        status: 0 | 401 | 429,
                        ..
                    }
                );
                if stop {
                    let left = total - i - 1;
                    if left > 0 && !json {
                        err(&format!("stopped: {left} more scan(s) not sent"));
                    }
                    break;
                }
            }
        }
    }
    if json {
        println!("{}", pretty(&Value::Array(results)));
    } else {
        let first = if args.dry_run {
            "ready"
        } else if args.wait {
            "published"
        } else {
            "accepted"
        };
        say(&format!(
            "\nDone: {done} {first}, {held} held for review, {failed} failed, of {total}."
        ));
    }
    Ok(if failed > 0 {
        EXIT_FAIL
    } else if held > 0 {
        EXIT_FLAGGED
    } else {
        EXIT_OK
    })
}

// ------------------------------------------------------------------------------------------- the others

fn cmd_status(args: StatusArgs, cfg: &Config) -> Result<u8> {
    let json = args.common.json;
    let api = client(&args.common, cfg, true)?;
    let c = if args.wait {
        wait_for(&api, json, args.timeout, args.poll, &args.id)?
    } else {
        api.contribution(&args.id)?
    };
    let files: Vec<String> = c
        .get("files")
        .and_then(Value::as_array)
        .map(|fs| {
            fs.iter()
                .map(|f| {
                    let band = f
                        .get("band")
                        .and_then(Value::as_str)
                        .filter(|b| !b.is_empty());
                    format!(
                        "{}{}",
                        show(f.get("filename")),
                        band.map(|b| format!(" ({b})")).unwrap_or_default()
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let files = if files.is_empty() {
        "—".to_owned()
    } else {
        files.join(", ")
    };
    let mut lines = vec![
        format!("Contribution {}", show(c.get("id"))),
        format!("  Satellite:  NORAD {}", show(c.get("norad_id"))),
        format!("  Captured:   {}", short_time(c.get("captured_at"))),
        format!("  Uploaded:   {}", short_time(c.get("created_at"))),
        format!("  Files:      {files}"),
        format!("  Status:     {}", status_text(str_of(&c, "status"))),
    ];
    if truthy(c.get("error")) {
        lines.push(format!("  Note:       {}", show(c.get("error"))));
    }
    out(json, &lines.join("\n"), &c);
    Ok(outcome(&c))
}

fn cmd_list(args: ListArgs, cfg: &Config) -> Result<u8> {
    let api = client(&args.common, cfg, true)?;
    let items = api.contributions(args.limit, args.status.as_deref())?;
    let list = items.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        out(args.common.json, "No uploads yet.", &items);
        return Ok(EXIT_OK);
    }
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|c| {
            vec![
                short_time(c.get("created_at")),
                show(c.get("norad_id")),
                short_time(c.get("captured_at")),
                status_text(str_of(c, "status")).to_owned(),
                show(c.get("id")),
                c.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect(),
            ]
        })
        .collect();
    out(
        args.common.json,
        &table(
            &rows,
            &["UPLOADED", "NORAD", "CAPTURED", "STATUS", "ID", "NOTE"],
        ),
        &items,
    );
    Ok(EXIT_OK)
}

fn cmd_satellites(args: SatellitesArgs, cfg: &Config) -> Result<u8> {
    let api = client(&args.common, cfg, false)?;
    let mut sats = api.satellites()?.as_array().cloned().unwrap_or_default();
    let lon = |s: &Value| s.get("sub_lon").and_then(Value::as_f64).unwrap_or(0.0);
    sats.sort_by(|a, b| lon(a).total_cmp(&lon(b)));
    let open = |s: &Value| {
        s.get("accepting_contributions").is_none() || truthy(s.get("accepting_contributions"))
    };
    let shown: Vec<Value> = sats.into_iter().filter(|s| args.all || open(s)).collect();
    if shown.is_empty() {
        out(
            args.common.json,
            "No satellites are open for contributions yet.",
            &json!(shown),
        );
        return Ok(EXIT_OK);
    }
    let rows: Vec<Vec<String>> = shown
        .iter()
        .map(|s| {
            let instrument = s
                .get("instrument")
                .and_then(Value::as_str)
                .filter(|i| !i.is_empty());
            let mut row = vec![
                show(s.get("norad_id")),
                show(s.get("name")),
                fmt_lon(lon(s)),
                instrument.unwrap_or("—").to_owned(),
            ];
            if args.all {
                row.push(if open(s) { "open" } else { "closed" }.to_owned());
            }
            row
        })
        .collect();
    let mut header = vec!["NORAD", "NAME", "POSITION", "INSTRUMENT"];
    if args.all {
        header.push("UPLOADS");
    }
    let title = if args.all {
        ""
    } else {
        "Satellites open for contributions:\n\n"
    };
    out(
        args.common.json,
        &format!("{title}{}", table(&rows, &header)),
        &json!(shown),
    );
    Ok(EXIT_OK)
}

fn cmd_whoami(args: WhoamiArgs, cfg: &Config) -> Result<u8> {
    let common = &args.common;
    let api = client(common, cfg, true)?;
    let mut me = api.me()?;
    // Servers before 0.2.5 have no /v1/me/limits: show the rest without it.
    let limits = api.my_limits().ok();
    let active = me.get("keys").and_then(Value::as_array).map_or(0, |keys| {
        keys.iter().filter(|k| !truthy(k.get("revoked_at"))).count()
    });
    let key = config::api_key(common.api_key.as_deref(), cfg);
    let mut lines = vec![
        format!(
            "{} <{}>",
            show(me.get("display_name")),
            show(me.get("email"))
        ),
        format!("  Role:     {}", show(me.get("role"))),
        format!("  Tier:     {}", show(me.get("tier"))),
    ];
    if let Some(l) = &limits {
        lines.extend(describe_limits(
            l,
            me.get("role").and_then(Value::as_str) == Some("admin"),
        ));
    }
    lines.extend([
        format!(
            "  Server:   {}",
            config::api_url(common.api_url.as_deref(), cfg)
        ),
        format!(
            "  Key:      {} ({active} active)",
            config::mask(key.as_deref())
        ),
    ]);
    if let (Some(l), Value::Object(m)) = (limits, &mut me) {
        m.insert("limits".to_owned(), l);
    }
    out(common.json, &lines.join("\n"), &me);
    Ok(EXIT_OK)
}

/// `whoami`'s lines about quotas: what's used of the hour and the day, and what one upload may hold.
fn describe_limits(l: &Value, admin: bool) -> Vec<String> {
    let n = |key: &str| l.get(key).and_then(Value::as_u64).unwrap_or(0);
    let quota = if truthy(l.get("unlimited")) {
        if admin {
            "none (admins aren't limited)".to_owned()
        } else {
            "none (switched off on this server)".to_owned()
        }
    } else {
        format!(
            "{} of {} files this hour (resets in {} min), {} of {} today (UTC)",
            n("files_this_hour"),
            n("files_per_hour"),
            n("hour_resets_in_s").div_ceil(60),
            human_size(n("bytes_today")),
            human_size(n("bytes_per_day")),
        )
    };
    vec![
        format!("  Limits:   {quota}"),
        format!(
            "  Uploads:  up to {} MB per file, {} files and {} MB per capture",
            mb(n("max_file_bytes")),
            n("max_files"),
            mb(n("max_capture_bytes"))
        ),
    ]
}

fn cmd_configure(args: ConfigureArgs, mut cfg: Config) -> Result<u8> {
    let mut changed = false;
    if let Some(key) = args.common.api_key.as_deref().filter(|k| !k.is_empty()) {
        cfg.insert("api_key".into(), json!(key));
        changed = true;
    }
    if let Some(url) = args.common.api_url.as_deref().filter(|u| !u.is_empty()) {
        cfg.insert("api_url".into(), json!(url.trim_end_matches('/')));
        changed = true;
    }
    let mut defaults: Map<String, Value> = cfg
        .get("defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for item in &args.default {
        let (key, value) = item.split_once('=').unwrap_or((item, ""));
        let key = key.trim().replace('-', "_");
        let kind = kind_of(&key)
            .filter(|_| item.contains('='))
            .ok_or_else(|| {
                let keys: Vec<&str> = DEFAULTABLE.iter().map(|(k, _)| *k).collect();
                Error::usage(format!(
                    "--default takes KEY=VALUE with KEY one of: {}",
                    keys.join(", ")
                ))
            })?;
        let value = kind
            .parse(value.trim())
            .ok_or_else(|| Error::usage(format!("{key} must be a {}", kind.name())))?;
        defaults.insert(key, value);
        changed = true;
    }
    for key in &args.unset {
        let key = key.replace('-', "_");
        if key == "api_key" || key == "api_url" {
            cfg.shift_remove(&key);
        } else {
            defaults.shift_remove(&key);
        }
        changed = true;
    }
    if defaults.is_empty() {
        cfg.shift_remove("defaults");
    } else {
        cfg.insert("defaults".into(), Value::Object(defaults.clone()));
    }
    let target = if args.local {
        config::local_path()
    } else {
        config::save_path()
    };
    let path = if changed || args.local {
        config::save(&cfg, target)?
    } else {
        config::config_path()
    };
    let path = std::path::absolute(&path).unwrap_or(path);

    let mut shown = cfg.clone();
    shown.insert(
        "api_key".into(),
        json!(config::mask(cfg.get("api_key").and_then(Value::as_str))),
    );
    let server = cfg.get("api_url").and_then(Value::as_str).map_or(
        format!("{} (default)", config::DEFAULT_API_URL),
        str::to_owned,
    );
    let mut lines = vec![
        format!(
            "{}: {}",
            if changed || args.local {
                "Saved"
            } else {
                "Config file"
            },
            path.display()
        ),
        format!("  Server:   {server}"),
        format!(
            "  API key:  {}",
            config::mask(cfg.get("api_key").and_then(Value::as_str))
        ),
    ];
    if !defaults.is_empty() {
        lines.push("  Upload defaults:".to_owned());
        let mut keys: Vec<&String> = defaults.keys().collect();
        keys.sort();
        lines.extend(
            keys.into_iter()
                .map(|k| format!("    {k} = {}", show(defaults.get(k)))),
        );
    }
    out(args.common.json, &lines.join("\n"), &Value::Object(shown));
    Ok(EXIT_OK)
}

/// Forget this computer's settings: delete the config file in use (with --all, every one heimdall reads).
/// The API key stays valid on the server, so `heimdall configure --api-key` logs in again.
fn cmd_logout(args: LogoutArgs) -> Result<u8> {
    let targets = if args.all {
        config::all_paths()
    } else {
        vec![config::config_path()]
    };
    let shown = |p: &std::path::Path| std::path::absolute(p).unwrap_or(p.to_path_buf());
    let mut removed = Vec::new();
    for path in &targets {
        if config::remove(path)? {
            removed.push(shown(path));
        }
    }
    let next = config::config_path();
    let still = next.is_file().then(|| shown(&next));
    let env_key = std::env::var("HEIMDALL_API_KEY").is_ok_and(|k| !k.is_empty());

    let mut lines = if removed.is_empty() {
        vec![format!(
            "Not logged in: no settings at {}.",
            shown(&targets[0]).display()
        )]
    } else {
        let mut lines = vec!["Logged out. Removed:".to_owned()];
        lines.extend(removed.iter().map(|p| format!("  {}", p.display())));
        lines
    };
    if let Some(path) = &still {
        lines.push(format!(
            "Settings now come from {}: run `heimdall logout` again to remove it too, or `heimdall logout --all`.",
            path.display()
        ));
    }
    if env_key {
        lines.push(
            "HEIMDALL_API_KEY is still set in this shell, so commands still use that key: `unset HEIMDALL_API_KEY`."
                .to_owned(),
        );
    }
    if !removed.is_empty() && still.is_none() {
        lines.push(
            "Your API key still works: log in again with `heimdall configure --api-key KEY`."
                .to_owned(),
        );
    }
    let data = json!({
        "removed": removed.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "config_in_use": still.map(|p| p.display().to_string()),
        "env_api_key": env_key,
    });
    out(args.common.json, &lines.join("\n"), &data);
    Ok(EXIT_OK)
}

// ------------------------------------------------------------------------------------------- entry point

/// How an error is told: the line for stderr, and with --json the object for stdout (None: not printed).
fn describe_error(error: &Error) -> (String, Option<Value>) {
    match error {
        Error::Usage(message) => (
            format!("heimdall: {message}"),
            Some(json!({ "error": message, "kind": "usage" })),
        ),
        Error::Api {
            status,
            message,
            retry_after,
        } => {
            let data = json!({
                "error": message,
                "kind": if *status == 0 { "network" } else { "http" },
                "http_status": if *status == 0 { Value::Null } else { json!(status) },
                "retry_after": retry_after,
            });
            let text = match status {
                401 => format!("the server didn't accept the API key: {message}"),
                429 => {
                    let wait = retry_after
                        .map(|s| format!(" (try again in {} min)", s / 60 + 1))
                        .unwrap_or_default();
                    format!("upload limit reached: {message}{wait}")
                }
                403 if message.contains("not open for contributions") => {
                    let first = message.split(". See ").next().unwrap_or(message);
                    format!(
                        "{first}. Run `heimdall satellites` for the list, or ask an admin to add it."
                    )
                }
                0 | 403 | 404 | 409 | 413 | 415 | 422 => message.clone(),
                _ => format!("{message} (HTTP {status})"),
            };
            (format!("heimdall: {text}"), Some(data))
        }
        Error::Fatal(message) => (message.clone(), None),
    }
}

fn report(error: Error, json: bool) -> u8 {
    let (text, data) = describe_error(&error);
    if let (true, Some(data)) = (json, data) {
        println!("{}", pretty(&data));
    }
    eprintln!("{text}");
    match error {
        Error::Usage(_) => EXIT_USAGE,
        _ => EXIT_FAIL,
    }
}

pub fn run(argv: Vec<OsString>) -> u8 {
    let path = config::config_path();
    let mut command = Cli::command().mut_subcommand("configure", |c| {
        c.long_about(format!(
            "Save settings to {} (readable only by you). heimdall reads $HEIMDALL_CONFIG, else \
             .heimdall/config.json in the current folder, else ~/.heimdall/config.json.",
            std::path::absolute(&path).unwrap_or(path.clone()).display()
        ))
    });
    let matches = match command.try_get_matches_from_mut(argv) {
        Ok(m) => m,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { EXIT_USAGE } else { EXIT_OK };
        }
    };
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return EXIT_USAGE;
        }
    };
    if cli.version {
        println!("heimdall-cli {VERSION}");
        return EXIT_OK;
    }
    let Some(cmd) = cli.command else {
        let _ = command.print_help();
        return EXIT_USAGE;
    };
    let json = cmd.common().json;
    if let Command::Logout(a) = cmd {
        // Needs no settings, so even an unreadable config file can be removed.
        return cmd_logout(a).unwrap_or_else(|e| report(e, json));
    }
    let result = config::load().and_then(|cfg| match cmd {
        Command::Upload(a) => cmd_upload(a, &cfg),
        Command::Status(a) => cmd_status(a, &cfg),
        Command::List(a) => cmd_list(a, &cfg),
        Command::Satellites(a) => cmd_satellites(a, &cfg),
        Command::Whoami(a) => cmd_whoami(a, &cfg),
        Command::Configure(a) => cmd_configure(a, cfg),
        Command::Logout(_) => unreachable!("handled above"),
    });
    result.unwrap_or_else(|e| report(e, json))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(fmt_lon(128.2), "128.2°E");
        assert_eq!(fmt_lon(-75.2), "75.2°W");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024 * 1024), "5120.0 GB");
        assert_eq!(
            short_time(Some(&json!("2026-12-05T03:05:00Z"))),
            "2026-12-05 03:05Z"
        );
        assert_eq!(short_time(Some(&Value::Null)), "—");
        let t = table(
            &[vec!["1".into(), "GEO-KOMPSAT-2A".into()]],
            &["NORAD", "NAME"],
        );
        assert_eq!(
            t,
            "NORAD  NAME\n-----  --------------\n1      GEO-KOMPSAT-2A"
        );
    }

    #[test]
    fn megabytes_like_the_server() {
        assert_eq!(mb(16 * 1024 * 1024), "16");
        assert_eq!(mb(512 * 1024), "0.5");
        assert_eq!(mb(100 * 1024 * 1024), "100");
    }

    #[test]
    fn limits_refuse_what_the_server_would() {
        const MB: u64 = 1024 * 1024;
        let limits =
            json!({"max_files": 2, "max_file_bytes": 16 * MB, "max_capture_bytes": 20 * MB});
        let files = |n: usize| -> Vec<(String, PathBuf)> {
            (0..n)
                .map(|i| (format!("B{i}.png"), PathBuf::from(format!("B{i}.png"))))
                .collect()
        };
        assert!(check_limits(&limits, &files(2), &[10 * MB, 10 * MB], 20 * MB).is_ok());
        let err = |f: &[(String, PathBuf)], sizes: &[u64]| {
            check_limits(&limits, f, sizes, sizes.iter().sum())
                .unwrap_err()
                .to_string()
        };
        assert!(err(&files(3), &[1, 1, 1]).contains("at most 2 files (this one has 3)"));
        assert!(
            err(&files(2), &[MB, 17 * MB])
                .contains("'B1.png' is 17.0 MB; the limit is 16 MB per file")
        );
        assert!(
            err(&files(2), &[11 * MB, 11 * MB])
                .contains("this capture is 22.0 MB; the limit is 20 MB per capture")
        );
        // A server that publishes no limits: nothing is refused here.
        assert!(check_limits(&json!({}), &files(30), &[0; 30], 0).is_ok());
    }
}
