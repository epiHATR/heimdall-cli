//! The commands: what each prints, and its exit status.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use clap::{CommandFactory, FromArgMatches};
use serde_json::{Map, Value, json};

use crate::VERSION;
use crate::api::{Client, TERMINAL};
use crate::cli::{
    Cli, Command, Common, ConfigureArgs, ListArgs, SatellitesArgs, StatusArgs, UploadArgs,
    WhoamiArgs,
};
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::metadata::{Upload, build, truthy};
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
            .and_then(|d| satdump::source_name(Path::new(d)).ok().flatten());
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

/// The server's record of the satellite, or None if it can't be had (unknown, or no connection).
fn satellite_info(common: &Common, cfg: &Config, norad: i64) -> Option<Value> {
    let api = client(common, cfg, false).ok()?;
    let sats = api.satellites().ok()?;
    sats.as_array()?
        .iter()
        .find(|s| s.get("norad_id").and_then(Value::as_i64) == Some(norad))
        .cloned()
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

fn cmd_upload(mut args: UploadArgs, cfg: &Config) -> Result<u8> {
    let json = args.common.json;
    let explicit_sat = args.sat_norad.is_some();
    let folder_sat = match &args.satdump {
        Some(dir) => satdump::identify(Path::new(dir))?,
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
    let upload = build(&args)?;
    let mut sizes = vec![];
    for (_, path) in &upload.files {
        let meta = std::fs::metadata(path)
            .map_err(|e| Error::fatal(format!("heimdall: can't read {}: {e}", path.display())))?;
        sizes.push(meta.len());
    }
    let total = sizes.iter().sum();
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
        satellite_info(&args.common, cfg, norad)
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
        out(json, &human, &data);
        return Ok(EXIT_OK);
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
        out(
            json,
            &format!("✓ Accepted: {id}\n  Follow it with: heimdall status {id} --wait"),
            &accepted,
        );
        return Ok(EXIT_OK);
    }
    if !json {
        say(&format!("✓ Accepted: {id}"));
    }
    let done = wait_for(&api, json, args.timeout, args.poll, &id)?;
    out(json, &describe_result(&done), &done);
    Ok(outcome(&done))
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
    let me = client(common, cfg, true)?.me()?;
    let active = me.get("keys").and_then(Value::as_array).map_or(0, |keys| {
        keys.iter().filter(|k| !truthy(k.get("revoked_at"))).count()
    });
    let key = config::api_key(common.api_key.as_deref(), cfg);
    let human = [
        format!(
            "{} <{}>",
            show(me.get("display_name")),
            show(me.get("email"))
        ),
        format!("  Role:     {}", show(me.get("role"))),
        format!("  Tier:     {}", show(me.get("tier"))),
        format!(
            "  Server:   {}",
            config::api_url(common.api_url.as_deref(), cfg)
        ),
        format!(
            "  Key:      {} ({active} active)",
            config::mask(key.as_deref())
        ),
    ]
    .join("\n");
    out(common.json, &human, &me);
    Ok(EXIT_OK)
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

// ------------------------------------------------------------------------------------------- entry point

fn report(error: Error, json: bool) -> u8 {
    match error {
        Error::Usage(message) => {
            err(&message);
            if json {
                println!("{}", pretty(&json!({ "error": message, "kind": "usage" })));
            }
            EXIT_USAGE
        }
        Error::Api {
            status,
            message,
            retry_after,
        } => {
            if json {
                let data = json!({
                    "error": message,
                    "kind": if status == 0 { "network" } else { "http" },
                    "http_status": if status == 0 { Value::Null } else { json!(status) },
                    "retry_after": retry_after,
                });
                println!("{}", pretty(&data));
            }
            match status {
                401 => err(&format!("the server didn't accept the API key: {message}")),
                429 => {
                    let wait = retry_after
                        .map(|s| format!(" (try again in {} min)", s / 60 + 1))
                        .unwrap_or_default();
                    err(&format!("upload limit reached: {message}{wait}"));
                }
                403 if message.contains("not open for contributions") => {
                    let first = message.split(". See ").next().unwrap_or(&message);
                    err(&format!(
                        "{first}. Run `heimdall satellites` for the list, or ask an admin to add it."
                    ));
                }
                0 | 403 | 404 | 409 | 413 | 415 | 422 => err(&message),
                _ => err(&format!("{message} (HTTP {status})")),
            }
            EXIT_FAIL
        }
        Error::Fatal(message) => {
            eprintln!("{message}");
            EXIT_FAIL
        }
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
    let result = config::load().and_then(|cfg| match cmd {
        Command::Upload(a) => cmd_upload(a, &cfg),
        Command::Status(a) => cmd_status(a, &cfg),
        Command::List(a) => cmd_list(a, &cfg),
        Command::Satellites(a) => cmd_satellites(a, &cfg),
        Command::Whoami(a) => cmd_whoami(a, &cfg),
        Command::Configure(a) => cmd_configure(a, cfg),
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
}
