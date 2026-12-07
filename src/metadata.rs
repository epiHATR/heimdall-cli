//! Build the upload's metadata document (the API's contribution contract) from command-line options.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use regex_lite::Regex;
use serde_json::{Map, Value, json};

use crate::cli::UploadArgs;
use crate::error::{Error, Result};
use crate::satdump;

/// Display modes, named after the products stations publish (see the server's contribution contract).
pub const MODES: [&str; 3] = ["color", "overlay", "lrit-fd"];
/// Modes a composite may add next to raw channels.
const CHANNEL_EXTRA_MODES: [&str; 1] = ["overlay"];
pub const MAX_FILES: usize = 24;

// Band names as SatDump and the agencies write them: IR105, VI006, WV063, SW038, NR016 (AMI),
// VIS006, IR108, HRV (SEVIRI), VIS06, IR38 (FCI), C13 (ABI/AGRI), B13 (AHI), and generic IR/VIS/WV.
// Bare channel numbers ("ch4") are not guessed: they mean different bands on different instruments.
static BAND_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:VI|VIS|NR|NIR|SW|WV|IR)\d{2,3}|[CB]\d{2}|HRV|VIS|NIR|IR|TIR|WV)$").unwrap()
});
static SAFE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$").unwrap());
static WAVELENGTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d+(?:\.\d+)?)\s*(?:um|µm|μm|micron)?$").unwrap());
static FREQUENCY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+(?:\.\d+)?)\s*([kKmMgG])?(?:hz|Hz|HZ|sps)?$").unwrap());
static UNSAFE_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap());

/// What will be sent: the metadata document and each file under its name in the metadata.
#[derive(Debug)]
pub struct Upload {
    pub metadata: Map<String, Value>,
    pub files: Files,
}

/// Each file to send: its name in the metadata, and where it is.
pub type Files = Vec<(String, PathBuf)>;

/// A path as Python's pathlib shows it: without `.` components (`./a/b.png` → `a/b.png`).
pub fn tidy(path: &Path) -> PathBuf {
    let tidy: PathBuf = path
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    if tidy.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        tidy
    }
}

/// Python-style truthiness, for "is this field given?" checks on JSON values.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn float(value: f64) -> Value {
    json!(value)
}

/// The band named in a file name, e.g. `GK-2A_IR105_20261205.png` → `IR105`.
pub fn guess_band(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy().to_uppercase();
    stem.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .rev()
        .find(|t| BAND_TOKEN.is_match(t))
        .map(str::to_owned)
}

pub fn parse_wavelength(text: &str) -> Option<f64> {
    WAVELENGTH
        .captures(text.trim())
        .and_then(|c| c[1].parse().ok())
}

/// `1692.14M`, `1.69214G`, `293883` → Hz.
pub fn parse_frequency(text: &str) -> Result<f64> {
    let bad = || {
        Error::usage(format!(
            "not a frequency: '{text}' (examples: 1692.14M, 293883)"
        ))
    };
    let caps = FREQUENCY.captures(text.trim()).ok_or_else(bad)?;
    let number: f64 = caps[1].parse().map_err(|_| bad())?;
    let factor = match caps
        .get(2)
        .map(|m| m.as_str().to_ascii_lowercase())
        .as_deref()
    {
        Some("k") => 1e3,
        Some("m") => 1e6,
        Some("g") => 1e9,
        _ => 1.0,
    };
    Ok(number * factor)
}

const OFFSET_FORMATS: [&str; 8] = [
    "%Y-%m-%dT%H:%M:%S%.f%:z",
    "%Y-%m-%dT%H:%M%:z",
    "%Y-%m-%d %H:%M:%S%.f%:z",
    "%Y-%m-%d %H:%M%:z",
    "%Y-%m-%dT%H:%M:%S%.f%z",
    "%Y-%m-%dT%H:%M%z",
    "%Y-%m-%d %H:%M:%S%.f%z",
    "%Y-%m-%d %H:%M%z",
];

const NAIVE_FORMATS: [&str; 11] = [
    "%Y-%m-%dT%H:%M:%S%.f",
    "%Y-%m-%dT%H:%M",
    "%Y-%m-%dT%H",
    "%Y-%m-%d %H:%M:%S%.f",
    "%Y-%m-%d %H:%M",
    "%Y%m%dT%H%M%S",
    "%Y%m%dT%H%M",
    "%Y%m%dT%H",
    "%Y-%m-%d_%H-%M-%S",
    "%Y-%m-%d_%H-%M",
    "%Y%m%d_%H%M%S",
];

/// An ISO-8601 UTC timestamp from common spellings. Times without a zone are taken as UTC.
pub fn parse_time(text: &str) -> Result<String> {
    let raw = text.trim();
    let bare = raw.trim_end_matches(['Z', 'z']);
    let iso = if bare.len() < raw.len() {
        format!("{bare}+00:00")
    } else {
        raw.to_owned()
    };
    let utc: Option<DateTime<Utc>> = OFFSET_FORMATS
        .iter()
        .find_map(|f| DateTime::parse_from_str(&iso, f).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| {
            NAIVE_FORMATS
                .iter()
                .find_map(|f| NaiveDateTime::parse_from_str(bare, f).ok())
                .or_else(|| {
                    NaiveDate::parse_from_str(bare, "%Y-%m-%d")
                        .ok()
                        .and_then(|d| d.and_hms_opt(0, 0, 0))
                })
                .map(|naive| naive.and_utc())
        });
    utc.map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .ok_or_else(|| {
            Error::usage(format!(
                "not a date and time: '{text}' (example: 2026-12-05T03:00:00Z)"
            ))
        })
}

/// `FILE[:BAND][:WAVELENGTH]`. A path that itself contains ':' (e.g. on Windows) still works.
fn split_spec(spec: &str) -> Result<(PathBuf, Vec<String>)> {
    if Path::new(spec).exists() {
        return Ok((PathBuf::from(spec), vec![]));
    }
    for n in [1, 2] {
        let mut parts: Vec<&str> = spec.rsplitn(n + 1, ':').collect();
        parts.reverse();
        if parts.len() == n + 1 && Path::new(parts[0]).exists() {
            return Ok((
                PathBuf::from(parts[0]),
                parts[1..].iter().map(|s| s.to_string()).collect(),
            ));
        }
    }
    let shown = spec.split(':').next().unwrap_or(spec);
    Err(Error::usage(format!("file not found: {shown}")))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A channel from `FILE`, `FILE:BAND`, `FILE:WAVELENGTH` or `FILE:BAND:WAVELENGTH`.
pub fn parse_channel(spec: &str) -> Result<(PathBuf, Map<String, Value>)> {
    let (path, extras) = split_spec(spec)?;
    let mut channel = Map::new();
    for extra in extras.iter().filter(|e| !e.is_empty()) {
        match parse_wavelength(extra) {
            Some(wl) => channel.insert("wavelength_um".into(), float(wl)),
            None => channel.insert("band".into(), json!(extra)),
        };
    }
    if !channel.contains_key("band") && !channel.contains_key("wavelength_um") {
        let name = file_name(&path);
        let band = guess_band(&path).ok_or_else(|| {
            Error::usage(format!(
                "can't tell which band {name} is: write it as {name}:BAND (e.g. :IR105) \
                 or {name}:WAVELENGTH (e.g. :10.5)"
            ))
        })?;
        channel.insert("band".into(), json!(band));
    }
    Ok((path, channel))
}

pub fn parse_mode(text: &str) -> Result<String> {
    let lower = text.to_lowercase();
    let mode = match lower.as_str() {
        "nature" => "color", // earlier names, still understood
        "inverse" => "lrit-fd",
        other => other,
    };
    if MODES.contains(&mode) {
        Ok(mode.to_owned())
    } else {
        Err(Error::usage(format!(
            "unknown mode '{text}': use {}",
            MODES.join(", ")
        )))
    }
}

/// A composite from `FILE:MODE` (or `FILE` with `--mode`).
pub fn parse_composite(spec: &str, default_mode: Option<&str>) -> Result<(PathBuf, String)> {
    let (path, extras) = split_spec(spec)?;
    if extras.len() > 1 {
        return Err(Error::usage(format!(
            "a composite is FILE:MODE, not '{spec}'"
        )));
    }
    if let Some(mode) = extras.first() {
        return Ok((path, parse_mode(mode)?));
    }
    if let Some(mode) = default_mode.filter(|m| !m.is_empty()) {
        return Ok((path, parse_mode(mode)?));
    }
    let name = file_name(&path);
    Err(Error::usage(format!(
        "which mode is {name}? write it as {name}:MODE ({}) or add --mode",
        MODES.join(", ")
    )))
}

/// The file name sent to the server, which accepts letters, digits, '.', '_' and '-'.
pub fn upload_name(path: &Path) -> String {
    let replaced = UNSAFE_CHARS.replace_all(&file_name(path), "_").into_owned();
    let name: String = replaced
        .trim_start_matches(['.', '_', '-'])
        .chars()
        .take(128)
        .collect();
    if name.is_empty() {
        "file".to_owned()
    } else {
        name
    }
}

fn put(target: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(v) = value {
        target.insert(key.to_owned(), v);
    }
}

fn some_str(value: &Option<String>) -> Option<Value> {
    value.as_ref().map(|s| json!(s))
}

fn some_float(value: Option<f64>) -> Option<Value> {
    value.map(float)
}

fn array(meta: &Map<String, Value>, key: &str) -> Vec<Value> {
    meta.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn object(meta: &Map<String, Value>, key: &str) -> Map<String, Value> {
    meta.get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Names that occur more than once, sorted.
fn repeated<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    let dupes: BTreeSet<&str> = names.into_iter().filter(|n| !seen.insert(*n)).collect();
    dupes.into_iter().collect()
}

/// Turn parsed options into the metadata document and the list of files to send.
///
/// `--metadata FILE` gives a starting document (for fields without a flag, such as calibration);
/// its file names are resolved next to it. `--satdump DIR` starts from a SatDump scan folder instead.
/// Flags override its top-level fields and add channels.
pub fn build(opts: &UploadArgs) -> Result<Upload> {
    let mut meta = Map::new();
    let mut files: Files = vec![];
    if let Some(dir) = &opts.satdump {
        if opts.metadata.is_some() {
            return Err(Error::usage("give --satdump or --metadata, not both"));
        }
        (meta, files) = satdump::load(Path::new(dir))?;
    } else if let Some(base) = &opts.metadata {
        let base = Path::new(base);
        let unreadable =
            |e: &dyn std::fmt::Display| Error::usage(format!("can't read {}: {e}", base.display()));
        let text = fs::read_to_string(base).map_err(|e| unreadable(&e))?;
        let Value::Object(doc) =
            serde_json::from_str::<Value>(&text).map_err(|e| unreadable(&e))?
        else {
            return Err(Error::usage(format!(
                "{} must hold a JSON object",
                base.display()
            )));
        };
        meta = doc;
        let mut listed = array(&meta, "channels");
        if truthy(meta.get("composite")) {
            listed.push(meta["composite"].clone());
        }
        listed.extend(array(&meta, "composites"));
        let folder = base.parent().unwrap_or(Path::new(""));
        for entry in &listed {
            let Some(name) = entry.get("file").and_then(Value::as_str) else {
                return Err(Error::usage(format!(
                    "{}: every channel and composite needs a \"file\"",
                    base.display()
                )));
            };
            let local = tidy(&folder.join(name));
            if !local.exists() {
                return Err(Error::usage(format!(
                    "{} refers to {name}, which isn't next to it",
                    base.display()
                )));
            }
            files.push((name.to_owned(), local));
        }
    }

    if let Some(norad) = opts.sat_norad {
        meta.insert("satellite".into(), json!({ "norad_id": norad }));
    }
    if !meta.contains_key("satellite") {
        return Err(Error::usage(
            "which satellite? give --sat-norad (see `heimdall satellites`)",
        ));
    }
    if let Some(t) = opts.captured_at.as_deref().filter(|t| !t.is_empty()) {
        meta.insert("captured_at".into(), json!(parse_time(t)?));
    }
    if !meta.contains_key("captured_at") {
        return Err(Error::usage(
            "when was it captured? give --captured-at (UTC start of the scan)",
        ));
    }
    if let Some(t) = opts.scan_end.as_deref().filter(|t| !t.is_empty()) {
        meta.insert("scan_end".into(), json!(parse_time(t)?));
    }
    put(&mut meta, "image_type", some_str(&opts.image_type));
    put(&mut meta, "license", some_str(&opts.license));

    let mut channels = array(&meta, "channels");
    for spec in opts.files.iter().chain(&opts.channel) {
        let (path, extras) = parse_channel(spec)?;
        let name = upload_name(&path);
        let mut channel = Map::new();
        channel.insert("file".into(), json!(name));
        channel.extend(extras);
        put(&mut channel, "bit_depth", opts.bit_depth.map(|b| json!(b)));
        put(&mut channel, "polarity", some_str(&opts.polarity));
        channels.push(Value::Object(channel));
        files.push((name, tidy(&path)));
    }
    if !channels.is_empty() {
        meta.insert("channels".into(), Value::Array(channels));
    }

    // Composites: rendered images of the scan, one per mode (e.g. a station's color, overlay and lrit-fd).
    let mut composites: Vec<Value> = vec![];
    if truthy(meta.get("composite")) {
        composites.push(meta.shift_remove("composite").unwrap());
    }
    if let Some(Value::Array(listed)) = meta.shift_remove("composites") {
        composites.extend(listed);
    }
    let mode = opts.mode.as_deref().filter(|m| !m.is_empty());
    if mode.is_some() && opts.composite.len() != 1 {
        return Err(Error::usage(
            "--mode goes with a single --composite; for several, write each as FILE:MODE",
        ));
    }
    for spec in &opts.composite {
        let (path, mode) = parse_composite(spec, mode)?;
        let name = upload_name(&path);
        composites.push(json!({ "file": name, "mode": mode }));
        files.push((name, tidy(&path)));
    }
    let mut modes: Vec<String> = vec![];
    for comp in &mut composites {
        let Some(given) = comp.get("mode").and_then(Value::as_str) else {
            return Err(Error::usage("every composite needs a \"mode\""));
        };
        let mode = parse_mode(given)?;
        comp["mode"] = json!(mode);
        modes.push(mode);
    }
    let twice = repeated(modes.iter().map(String::as_str));
    if !twice.is_empty() {
        return Err(Error::usage(format!(
            "one composite per mode: {} twice",
            twice.join(", ")
        )));
    }
    if !composites.is_empty() {
        meta.insert("composites".into(), Value::Array(composites));
    }

    let extra: BTreeSet<&str> = modes
        .iter()
        .map(String::as_str)
        .filter(|m| !CHANNEL_EXTRA_MODES.contains(m))
        .collect();
    if truthy(meta.get("channels")) && !extra.is_empty() {
        return Err(Error::usage(format!(
            "with channel images, composites may only add {} (the server renders {} from the channels); \
             give one or the other",
            CHANNEL_EXTRA_MODES.join(", "),
            extra.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    if !truthy(meta.get("channels")) && modes.is_empty() {
        return Err(Error::usage(
            "nothing to upload: give channel image files (preferred) or --composite FILE:MODE",
        ));
    }

    let dupes = repeated(files.iter().map(|(n, _)| n.as_str()));
    if !dupes.is_empty() {
        return Err(Error::usage(format!(
            "two files would upload as the same name: {}; rename one",
            dupes.join(", ")
        )));
    }
    if files.len() > MAX_FILES {
        return Err(Error::usage(format!(
            "at most {MAX_FILES} files per capture"
        )));
    }
    if let Some((name, _)) = files.iter().find(|(n, _)| !SAFE_NAME.is_match(n)) {
        return Err(Error::usage(format!(
            "file name '{name}' isn't accepted (letters, digits, '.', '_' and '-')"
        )));
    }

    let mut geometry = object(&meta, "geometry");
    put(&mut geometry, "sub_lon", some_float(opts.sub_lon));
    if opts.disk_center.is_some() != opts.disk_radius.is_some() {
        return Err(Error::usage(
            "give --disk-center and --disk-radius together",
        ));
    }
    if let (Some(center), Some(radius)) = (&opts.disk_center, opts.disk_radius) {
        let xy: Vec<Option<f64>> = center.split(',').map(|v| v.trim().parse().ok()).collect();
        let [Some(x), Some(y)] = xy[..] else {
            return Err(Error::usage(
                "--disk-center is X,Y in pixels, e.g. 1100,1100",
            ));
        };
        geometry.insert("disk_center_px".into(), json!([x, y]));
        geometry.insert("disk_radius_px".into(), float(radius));
    }
    if !geometry.is_empty() {
        meta.insert("geometry".into(), Value::Object(geometry));
    }

    let mut reception = object(&meta, "reception");
    put(&mut reception, "downlink", some_str(&opts.downlink));
    for (key, text) in [
        ("frequency_hz", &opts.frequency),
        ("sample_rate_hz", &opts.sample_rate),
        ("symbol_rate", &opts.symbol_rate),
    ] {
        if let Some(t) = text.as_deref().filter(|t| !t.is_empty()) {
            reception.insert(key.into(), float(parse_frequency(t)?));
        }
    }
    put(&mut reception, "modulation", some_str(&opts.modulation));
    put(&mut reception, "snr_db", some_float(opts.snr_db));
    put(&mut reception, "ber", some_float(opts.ber));
    put(&mut reception, "decoder", some_str(&opts.decoder));
    put(&mut reception, "sdr", some_str(&opts.sdr));
    put(&mut reception, "antenna", some_str(&opts.antenna));
    put(&mut reception, "notes", some_str(&opts.notes));
    put(&mut reception, "iq_recording_url", some_str(&opts.iq_url));
    if !reception.is_empty() {
        meta.insert("reception".into(), Value::Object(reception));
    }

    if opts.station_lat.is_some() != opts.station_lon.is_some() {
        return Err(Error::usage(
            "give --station-lat and --station-lon together",
        ));
    }
    if let (Some(lat), Some(lon)) = (opts.station_lat, opts.station_lon) {
        let mut station = Map::new();
        station.insert("lat".into(), float(lat));
        station.insert("lon".into(), float(lon));
        put(&mut station, "name", some_str(&opts.station_name));
        meta.insert("station".into(), Value::Object(station));
    }

    Ok(Upload {
        metadata: meta,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_upload;

    /// A folder with the images the tests refer to; specs are given as absolute paths.
    struct Images(tempfile::TempDir);

    impl Images {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for name in [
                "IR105.png",
                "VI006.png",
                "GK-2A_WV063_20261205.png",
                "ch4.png",
                "my image.png",
                "fc.png",
            ] {
                fs::write(dir.path().join(name), b"\x89PNG fake").unwrap();
            }
            Images(dir)
        }
        fn p(&self, spec: &str) -> String {
            self.0.path().join(spec).to_string_lossy().into_owned()
        }
        /// Upload flags, with every argument that names a file here made absolute.
        fn build(&self, argv: &[&str]) -> Result<Upload> {
            let argv: Vec<String> = argv
                .iter()
                .map(|a| {
                    let file = a.split(':').next().unwrap();
                    if self.0.path().join(file).exists() && !a.starts_with('-') {
                        self.p(a)
                    } else {
                        a.to_string()
                    }
                })
                .collect();
            build(&parse_upload(
                &argv.iter().map(String::as_str).collect::<Vec<_>>(),
            ))
        }
    }

    fn message(r: Result<Upload>) -> String {
        match r {
            Err(Error::Usage(m)) => m,
            other => panic!("expected a usage error, got {other:?}"),
        }
    }

    #[test]
    fn guesses_bands() {
        for (name, band) in [
            ("IR105.png", Some("IR105")),
            ("GK-2A_IR105_20261205_0300.png", Some("IR105")),
            ("goes19_C13.png", Some("C13")),
            ("himawari-B03.png", Some("B03")),
            ("msg4-IR108.tif", Some("IR108")),
            ("VIS006.png", Some("VIS006")),
            ("ch4.png", None),
            ("image.png", None),
        ] {
            assert_eq!(guess_band(Path::new(name)).as_deref(), band, "{name}");
        }
    }

    #[test]
    fn parses_channel_specs() {
        let im = Images::new();
        let ch = |s: &str| Value::Object(parse_channel(&im.p(s)).unwrap().1);
        assert_eq!(ch("IR105.png"), json!({"band": "IR105"}));
        assert_eq!(ch("ch4.png:IR105"), json!({"band": "IR105"}));
        assert_eq!(ch("ch4.png:10.5"), json!({"wavelength_um": 10.5}));
        assert_eq!(
            ch("ch4.png:IR105:10.35um"),
            json!({"band": "IR105", "wavelength_um": 10.35})
        );
        assert!(
            matches!(parse_channel(&im.p("ch4.png")), Err(Error::Usage(m)) if m.contains("can't tell which band"))
        );
        assert!(
            matches!(parse_channel("missing.png:IR105"), Err(Error::Usage(m)) if m.contains("file not found"))
        );
    }

    #[test]
    fn parses_times() {
        for (text, iso) in [
            ("2026-12-05T03:00:00Z", "2026-12-05T03:00:00Z"),
            ("2026-12-05T03:00Z", "2026-12-05T03:00:00Z"),
            ("2026-12-05T12:00:00+09:00", "2026-12-05T03:00:00Z"),
            ("2026-12-05T10:00+07:00", "2026-12-05T03:00:00Z"),
            ("2026-12-05T03:00:00.250Z", "2026-12-05T03:00:00Z"),
            ("2026-12-05 03:00", "2026-12-05T03:00:00Z"), // no zone: UTC
            ("20261205T0300", "2026-12-05T03:00:00Z"),
            ("20261205T030006Z", "2026-12-05T03:00:06Z"),
            ("2026-12-05_03-00-00", "2026-12-05T03:00:00Z"),
            ("2026-12-05", "2026-12-05T00:00:00Z"),
        ] {
            assert_eq!(parse_time(text).unwrap(), iso, "{text}");
        }
        assert!(parse_time("yesterday").is_err());
    }

    #[test]
    fn parses_frequencies() {
        assert!((parse_frequency("1692.14M").unwrap() - 1_692_140_000.0).abs() < 1e-3);
        assert_eq!(parse_frequency("293883").unwrap(), 293883.0);
        assert!((parse_frequency("293.883k").unwrap() - 293_883.0).abs() < 1e-6);
        assert!(parse_frequency("fast").is_err());
    }

    #[test]
    fn builds_a_full_upload() {
        let im = Images::new();
        #[rustfmt::skip]
        let up = im.build(&[
            "--sat-norad", "43823", "--captured-at", "2026-12-05T03:00Z", "IR105.png", "-c", "ch4.png:VI006",
            "--downlink", "LRIT", "--frequency", "1692.14M", "--snr-db", "7.4", "--decoder", "SatDump 1.2.2",
            "--station-lat", "21.03", "--station-lon", "105.85", "--station-name", "Rooftop", "--bit-depth", "8",
        ]).unwrap();
        let m = &up.metadata;
        assert_eq!(m["satellite"], json!({"norad_id": 43823}));
        assert_eq!(m["captured_at"], "2026-12-05T03:00:00Z");
        assert_eq!(
            m["channels"],
            json!([
                {"file": "IR105.png", "band": "IR105", "bit_depth": 8},
                {"file": "ch4.png", "band": "VI006", "bit_depth": 8},
            ])
        );
        let rx = &m["reception"];
        assert!((rx["frequency_hz"].as_f64().unwrap() - 1.69214e9).abs() < 1e-3);
        assert_eq!(rx["downlink"], "LRIT");
        assert_eq!(rx["snr_db"], 7.4);
        assert_eq!(rx["decoder"], "SatDump 1.2.2");
        assert_eq!(rx.as_object().unwrap().len(), 4);
        assert_eq!(
            m["station"],
            json!({"lat": 21.03, "lon": 105.85, "name": "Rooftop"})
        );
        assert_eq!(
            up.files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["IR105.png", "ch4.png"]
        );
        assert!(!m.contains_key("license") && !m.contains_key("geometry")); // server defaults apply
    }

    #[test]
    fn renames_unsafe_file_names() {
        let im = Images::new();
        let up = im
            .build(&[
                "--sat",
                "43823",
                "--captured-at",
                "2026-12-05T03:00Z",
                "my image.png:IR105",
            ])
            .unwrap();
        assert_eq!(up.metadata["channels"][0]["file"], "my_image.png");
        assert_eq!(
            up.files[0],
            ("my_image.png".to_owned(), im.0.path().join("my image.png"))
        );
        assert_eq!(
            upload_name(Path::new("..hidden file!.png")),
            "hidden_file_.png"
        );
        assert_eq!(upload_name(Path::new("___")), "file");
    }

    #[test]
    fn composite() {
        let im = Images::new();
        let base = ["--sat", "43823", "--captured-at", "2026-12-05T03:00Z"];
        let with = |extra: &[&str]| im.build(&[&base[..], extra].concat());
        let up = with(&["--composite", "fc.png", "--mode", "color"]).unwrap();
        assert_eq!(
            up.metadata["composites"],
            json!([{"file": "fc.png", "mode": "color"}])
        );
        assert!(!up.metadata.contains_key("channels"));
        let up = with(&["--composite", "fc.png:nature"]).unwrap(); // an earlier mode name
        assert_eq!(
            up.metadata["composites"],
            json!([{"file": "fc.png", "mode": "color"}])
        );
        assert!(message(with(&["--composite", "fc.png"])).contains("which mode"));
        assert!(message(with(&["--composite", "fc.png:thermal"])).contains("unknown mode"));
    }

    #[test]
    fn several_composites() {
        let im = Images::new();
        for name in ["color.webp", "overlay.webp", "lrit.webp"] {
            fs::write(im.0.path().join(name), b"RIFF fake").unwrap();
        }
        let base = ["--sat", "43823", "--captured-at", "2026-12-05T03:00Z"];
        let with = |extra: &[&str]| im.build(&[&base[..], extra].concat());
        #[rustfmt::skip]
        let up = with(&[
            "--composite", "color.webp:color", "--composite", "overlay.webp:overlay", "--composite", "lrit.webp:lrit-fd",
        ]).unwrap();
        assert_eq!(
            up.metadata["composites"],
            json!([
                {"file": "color.webp", "mode": "color"},
                {"file": "overlay.webp", "mode": "overlay"},
                {"file": "lrit.webp", "mode": "lrit-fd"},
            ])
        );
        assert_eq!(
            up.files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["color.webp", "overlay.webp", "lrit.webp"]
        );
        let twice = with(&[
            "--composite",
            "color.webp:color",
            "--composite",
            "overlay.webp:color",
        ]);
        assert!(message(twice).contains("one composite per mode"));
        let mode = with(&[
            "--composite",
            "color.webp",
            "--composite",
            "overlay.webp",
            "--mode",
            "color",
        ]);
        assert!(message(mode).contains("single --composite"));
        assert!(
            message(with(&["IR105.png", "--composite", "color.webp:color"]))
                .contains("may only add overlay")
        );
        let up = with(&["IR105.png", "--composite", "overlay.webp:overlay"]).unwrap();
        assert_eq!(
            up.metadata["composites"],
            json!([{"file": "overlay.webp", "mode": "overlay"}])
        );
    }

    #[test]
    fn build_errors() {
        let im = Images::new();
        let t = ["--captured-at", "2026-12-05T03:00Z"];
        let s = ["--sat", "43823"];
        for (argv, text) in [
            ([&t[..], &["IR105.png"]].concat(), "which satellite"),
            ([&s[..], &["IR105.png"]].concat(), "when was it captured"),
            ([&s[..], &t[..]].concat(), "nothing to upload"),
            (
                [&s[..], &t[..], &["IR105.png", "IR105.png"]].concat(),
                "same name",
            ),
            (
                [&s[..], &t[..], &["IR105.png", "--station-lat", "1"]].concat(),
                "together",
            ),
            (
                [&s[..], &t[..], &["IR105.png", "--disk-radius", "9"]].concat(),
                "together",
            ),
            (
                [
                    &s[..],
                    &t[..],
                    &["IR105.png", "--disk-center", "1,2,3", "--disk-radius", "9"],
                ]
                .concat(),
                "X,Y",
            ),
        ] {
            let m = message(im.build(&argv));
            assert!(m.contains(text), "{argv:?}: {m}");
        }
    }

    #[test]
    fn metadata_file_as_a_base() {
        let im = Images::new();
        fs::write(
            im.0.path().join("meta.json"),
            r#"{"satellite": {"norad_id": 41836}, "captured_at": "2026-12-05T03:00:00Z",
                "channels": [{"file": "IR105.png", "band": "B13", "calibration": {"unit": "kelvin", "gain": 0.1}}]}"#,
        )
        .unwrap();
        let meta = im.p("meta.json");
        let up = im
            .build(&["--metadata", &meta, "--sat", "43823", "VI006.png"])
            .unwrap();
        assert_eq!(up.metadata["satellite"], json!({"norad_id": 43823})); // flags win
        assert_eq!(
            up.metadata["channels"][0]["calibration"],
            json!({"unit": "kelvin", "gain": 0.1})
        );
        assert_eq!(
            up.files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["IR105.png", "VI006.png"]
        );
    }

    #[test]
    fn disk_geometry_and_tidy_paths() {
        let im = Images::new();
        #[rustfmt::skip]
        let up = im.build(&[
            "--sat", "43823", "--captured-at", "2026-12-05T03:00Z", "IR105.png",
            "--disk-center", "1100, 1100.5", "--disk-radius", "1084", "--sub-lon", "-75.2",
        ]).unwrap();
        assert_eq!(
            up.metadata["geometry"],
            json!({"sub_lon": -75.2, "disk_center_px": [1100.0, 1100.5], "disk_radius_px": 1084.0})
        );
        assert_eq!(tidy(Path::new("./a/./b.png")), PathBuf::from("a/b.png"));
        assert_eq!(tidy(Path::new("")), PathBuf::from("."));
    }
}
