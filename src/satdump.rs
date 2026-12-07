//! Read a SatDump product folder (`product.cbor` plus its images) into an upload.
//!
//! SatDump writes, for each decoded scan, a folder such as `IMAGES/GK-2A/2026-12-06_14-40-06/` holding:
//!
//! - `product.cbor`: the scan's description: satellite, time, instrument, the projection of the images
//!   and, per channel, a table from pixel value (count) to brightness temperature or reflectance;
//! - the raw channel images it lists (`GK2A_IR105_20261206T144006Z.png`);
//! - rendered products: `*_map.png` (the image with coastlines and borders drawn on it) and other
//!   `*_rgb_*.png` renderings.
//!
//! The upload sends the raw channels with their calibration tables and exact geometry, so the server
//! renders every mode from physical values, plus the `*_map.png` as the overlay mode. The other
//! renderings add nothing the server can't make from the channels, so they stay at home.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use chrono::DateTime;
use ciborium::Value as Cbor;
use regex_lite::Regex;
use serde_json::{Map, Value, json};

use crate::error::{Error, Result};
use crate::metadata::{Files, tidy, upload_name};

pub const PRODUCT: &str = "product.cbor";

/// SatDump's product_source names → NORAD catalog numbers.
const SATELLITES: [(&str, i64); 10] = [
    ("GK-2A", 43823),
    ("GEO-KOMPSAT-2A", 43823),
    ("HIMAWARI-8", 40267),
    ("HIMAWARI-9", 41836),
    ("GOES-16", 41866),
    ("GOES-17", 43226),
    ("GOES-18", 51850),
    ("FY-4A", 41882),
    ("ELEKTRO-L2", 41105),
    ("ELEKTRO-L3", 44903),
];

// Geostationary geometry (WGS84), as the server's geometry module uses it.
const A: f64 = 6378137.0;
const H: f64 = 35786023.0;

/// Projection metres from the disk centre to the equator's limb.
fn limb_x_m() -> f64 {
    (A / (A + H)).asin() * H
}

const MAX_TABLE: usize = 4096;

static DOWNLINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)_(lrit|hrit|grb|hrpt|ggak)(?:_|$)").unwrap());
static FREQ: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*(GHz|MHz)").unwrap());

// ------------------------------------------------------------------------------------------- CBOR helpers

fn get<'a>(value: &'a Cbor, key: &str) -> Option<&'a Cbor> {
    value
        .as_map()?
        .iter()
        .find(|(k, _)| k.as_text() == Some(key))
        .map(|(_, v)| v)
}

fn number(value: &Cbor) -> Option<f64> {
    match value {
        Cbor::Integer(i) => Some(i128::from(*i) as f64),
        Cbor::Float(f) => Some(*f),
        _ => None,
    }
}

fn integer(value: &Cbor) -> Option<i128> {
    match value {
        Cbor::Integer(i) => Some(i128::from(*i)),
        _ => None,
    }
}

fn text(value: Option<&Cbor>) -> Option<String> {
    match value? {
        Cbor::Text(s) if !s.is_empty() => Some(s.clone()),
        Cbor::Integer(i) => Some(i128::from(*i).to_string()),
        _ => None,
    }
}

fn truthy(value: Option<&Cbor>) -> bool {
    match value {
        None | Some(Cbor::Null) => false,
        Some(Cbor::Bool(b)) => *b,
        Some(Cbor::Integer(i)) => i128::from(*i) != 0,
        Some(Cbor::Float(f)) => *f != 0.0,
        Some(Cbor::Text(s)) => !s.is_empty(),
        Some(Cbor::Array(a)) => !a.is_empty(),
        Some(Cbor::Map(m)) => !m.is_empty(),
        Some(_) => true,
    }
}

/// `x` rounded to `digits` decimals, as Python's `round(x, digits)`.
fn round(x: f64, digits: usize) -> f64 {
    format!("{x:.digits$}").parse().unwrap_or(x)
}

// ------------------------------------------------------------------------------------------- reading

fn load_cbor(path: &Path) -> Result<Cbor> {
    let unreadable =
        |e: &dyn std::fmt::Display| Error::usage(format!("can't read {}: {e}", path.display()));
    let bytes = fs::read(path).map_err(|e| unreadable(&e))?;
    let value: Cbor = ciborium::from_reader(&bytes[..]).map_err(|e| unreadable(&e))?;
    if value.as_map().is_none() {
        return Err(Error::usage(format!(
            "{} isn't a SatDump product",
            path.display()
        )));
    }
    Ok(value)
}

/// The `product.cbor` for a folder (or the file itself).
pub fn product_path(target: &Path) -> Result<PathBuf> {
    let path = if target.is_dir() {
        target.join(PRODUCT)
    } else {
        target.to_path_buf()
    };
    if !path.exists() {
        return Err(Error::usage(format!(
            "no {PRODUCT} in {}: give the folder of one SatDump scan",
            tidy(target).display()
        )));
    }
    Ok(path)
}

fn satellite_of(product: &Cbor) -> Option<i64> {
    let source = text(get(product, "product_source"))?
        .to_uppercase()
        .replace(' ', "-");
    SATELLITES
        .iter()
        .find(|(name, _)| *name == source)
        .map(|(_, norad)| *norad)
}

/// The NORAD number of the satellite a SatDump folder is from, when SatDump names a known one.
pub fn identify(target: &Path) -> Result<Option<i64>> {
    Ok(satellite_of(&load_cbor(&product_path(target)?)?))
}

/// The satellite as SatDump names it in `product.cbor` (e.g. `GK-2A`).
pub fn source_name(target: &Path) -> Result<Option<String>> {
    Ok(text(get(
        &load_cbor(&product_path(target)?)?,
        "product_source",
    )))
}

/// Width and height from a PNG header, without decoding the image.
pub fn png_size(path: &Path) -> Option<(u32, u32)> {
    let mut head = [0u8; 24];
    fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    if &head[..8] != b"\x89PNG\r\n\x1a\n" || &head[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(head[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(head[20..24].try_into().unwrap());
    Some((width, height))
}

/// A channel's count → value table as the server's `calibration`, or None if it isn't usable.
///
/// The unit follows from the values: 100–400 is brightness temperature (K), 0–1.5 reflectance.
pub fn calibration_of(table: Option<&Cbor>) -> Option<Value> {
    let entries = table?.as_array()?;
    let mut pairs: Vec<(f64, f64)> = vec![];
    for entry in entries {
        let pair = entry.as_array().filter(|p| p.len() == 2)?;
        let (count, value) = (number(&pair[0])?, number(&pair[1])?);
        if count.is_finite()
            && value.is_finite()
            && pairs.last().is_none_or(|(last, _)| count > *last)
        {
            pairs.push((count, round(value, 4)));
        }
    }
    if pairs.len() < 2 {
        return None;
    }
    if pairs.len() > MAX_TABLE {
        // Thin very long (e.g. 16-bit) tables, keeping both ends.
        let step = pairs.len().div_ceil(MAX_TABLE - 1);
        let last = *pairs.last().unwrap();
        let keep_last = (pairs.len() - 1) % step != 0;
        pairs = pairs.into_iter().step_by(step).collect();
        if keep_last {
            pairs.push(last);
        }
    }
    let unit = if pairs.iter().all(|(_, v)| (100.0..=400.0).contains(v)) {
        "kelvin"
    } else if pairs.iter().all(|(_, v)| (0.0..=1.5).contains(v)) {
        "reflectance"
    } else {
        return None;
    };
    let table: Vec<Value> = pairs.into_iter().map(|(c, v)| json!([c, v])).collect();
    Some(json!({ "type": "table", "unit": unit, "table": table }))
}

/// The disk's centre and radius in image pixels from SatDump's geos `projection_cfg`.
///
/// `offset_x/y` are the projection coordinates (metres) of the image's top-left corner and
/// `scalar_x/y` the size of one pixel; the server counts pixels from their centres.
pub fn geometry_of(
    projection: Option<&Cbor>,
    image_size: Option<(u32, u32)>,
) -> Option<Map<String, Value>> {
    let projection = projection.filter(|p| p.as_map().is_some())?;
    if get(projection, "type").and_then(Cbor::as_text) != Some("geos") {
        return None;
    }
    let field = |key: &str| get(projection, key).and_then(number);
    let (width, sx, sy, ox, oy) = (
        field("width")?,
        field("scalar_x")?,
        field("scalar_y")?,
        field("offset_x")?,
        field("offset_y")?,
    );
    if sx == 0.0 || sy == 0.0 || width <= 0.0 {
        return None;
    }
    // The image file may be a resized copy of the projected grid.
    let k = image_size.map_or(1.0, |(w, _)| f64::from(w) / width);
    let mut geometry = Map::new();
    geometry.insert(
        "disk_center_px".into(),
        json!([
            round((-ox / sx) * k - 0.5, 3),
            round((-oy / sy) * k - 0.5, 3)
        ]),
    );
    geometry.insert(
        "disk_radius_px".into(),
        json!(round(limb_x_m() / sx.abs() * k, 3)),
    );
    geometry.insert(
        "sweep".into(),
        json!(if truthy(get(projection, "sweep_x")) {
            "x"
        } else {
            "y"
        }),
    );
    if let Some(lon0) = field("lon0") {
        geometry.insert("sub_lon".into(), json!(round(lon0, 4)));
    }
    Some(geometry)
}

/// What SatDump's live-output folder name tells, e.g. `2026-12-06_14-33_gk2a_lrit_1.69214 GHz`.
fn reception_from_path(folder: &Path) -> Map<String, Value> {
    let mut reception = Map::new();
    for part in folder.components() {
        let Component::Normal(part) = part else {
            continue;
        };
        let part = part.to_string_lossy();
        if let Some(m) = DOWNLINK.captures(&part) {
            reception.insert("downlink".into(), json!(m[1].to_uppercase()));
        }
        if let Some(f) = FREQ.captures(&part) {
            let scale = if f[2].eq_ignore_ascii_case("ghz") {
                1e9
            } else {
                1e6
            };
            let hz = (f[1].parse::<f64>().unwrap_or(0.0) * scale).round_ties_even();
            reception.insert("frequency_hz".into(), json!(hz as i64));
        }
    }
    reception
}

/// The metadata document and files for one SatDump scan folder.
pub fn load(target: &Path) -> Result<(Map<String, Value>, Files)> {
    let path = product_path(target)?;
    let folder = tidy(path.parent().unwrap_or(Path::new("")));
    let product = load_cbor(&path)?;

    let mut meta = Map::new();
    if let Some(norad) = satellite_of(&product) {
        meta.insert("satellite".into(), json!({ "norad_id": norad }));
    }
    if let Some(ts) = get(&product, "product_timestamp")
        .and_then(number)
        .filter(|t| *t > 0.0)
    {
        let micros = (ts * 1e6).round_ties_even() as i64;
        if let Some(dt) = DateTime::from_timestamp_micros(micros) {
            meta.insert(
                "captured_at".into(),
                json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
            );
        }
    }

    let empty = vec![];
    let images = get(&product, "images")
        .and_then(Cbor::as_array)
        .unwrap_or(&empty);
    let calibration = get(&product, "calibration").filter(|c| c.as_map().is_some());
    let bit_depth = get(&product, "bit_depth")
        .and_then(integer)
        .filter(|b| [8, 10, 12, 16].contains(b));
    let mut channels: Vec<Value> = vec![];
    let mut files: Files = vec![];
    let mut ref_size: Option<(u32, u32)> = None;
    for image in images.iter().filter(|i| i.as_map().is_some()) {
        let Some(file) = text(get(image, "file")) else {
            continue;
        };
        let local = tidy(&folder.join(&file));
        if !local.exists() {
            return Err(Error::usage(format!(
                "{PRODUCT} lists {file}, which isn't in {}",
                folder.display()
            )));
        }
        let name = upload_name(&local);
        let band = text(get(image, "name"))
            .ok_or_else(|| Error::usage(format!("{PRODUCT} doesn't name the band of {file}")))?;
        let mut channel = Map::new();
        channel.insert("file".into(), json!(name));
        channel.insert("band".into(), json!(band));
        if let Some(b) = bit_depth {
            channel.insert("bit_depth".into(), json!(b as i64));
        }
        if let Some(cal) = calibration_of(calibration.and_then(|c| get(c, &band))) {
            channel.insert("calibration".into(), cal);
        }
        channels.push(Value::Object(channel));
        ref_size = ref_size.or_else(|| png_size(&local));
        files.push((name, local));
    }
    if channels.is_empty() {
        return Err(Error::usage(format!("{PRODUCT} lists no channel images")));
    }
    meta.insert("channels".into(), Value::Array(channels));

    if let Some(geometry) = geometry_of(get(&product, "projection_cfg"), ref_size) {
        meta.insert("geometry".into(), Value::Object(geometry));
    }

    // The rendering with coastlines drawn on it is the overlay mode.
    let mut maps: Vec<PathBuf> = fs::read_dir(&folder)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.is_file()
                        && p.file_name()
                            .is_some_and(|n| n.to_string_lossy().ends_with("_map.png"))
                })
                .map(|p| tidy(&p))
                .collect()
        })
        .unwrap_or_default();
    maps.sort();
    if let Some(map) = maps.into_iter().next() {
        let name = upload_name(&map);
        meta.insert(
            "composites".into(),
            json!([{ "file": name, "mode": "overlay" }]),
        );
        files.push((name, map));
    }

    let reception = reception_from_path(&folder);
    if !reception.is_empty() {
        meta.insert("reception".into(), Value::Object(reception));
    }
    Ok((meta, files))
}

/// How many levels of subfolders `find_scans` searches. SatDump's live output is laid out as
/// `live_output/<pass>/IMAGES/<satellite>/<scan>/`: 4 levels, plus one for the folder above it.
pub const SEARCH_DEPTH: usize = 5;

const IMAGE_EXTENSIONS: [&str; 8] = ["png", "jpg", "jpeg", "tif", "tiff", "jp2", "j2k", "bmp"];

/// The SatDump scans at or below `root`, newest first, and how many duplicate copies were left out.
///
/// A folder holding `product.cbor` is a scan, and isn't searched further. Otherwise its subfolders are,
/// up to [`SEARCH_DEPTH`] levels down, skipping hidden folders and symbolic links. When overlapping passes
/// recorded the same scan (same satellite and time), only the fullest copy (most image bytes) is kept.
pub fn find_scans(root: &Path) -> Result<(Vec<PathBuf>, usize)> {
    if root.is_file() {
        return Ok((vec![root.to_path_buf()], 0)); // product.cbor itself
    }
    if !root.is_dir() {
        return Err(Error::usage(format!("no such folder: {}", root.display())));
    }
    let mut found: Vec<PathBuf> = vec![];
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if dir.join(PRODUCT).is_file() {
            found.push(tidy(&dir));
            continue;
        }
        if depth == SEARCH_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subfolders: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) // not following symbolic links
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.path())
            .collect();
        subfolders.sort();
        queue.extend(subfolders.into_iter().map(|d| (d, depth + 1)));
    }

    struct Found {
        folder: PathBuf,
        source: Option<String>,
        captured: Option<f64>,
        bytes: u64,
    }
    let mut scans: Vec<Found> = found
        .into_iter()
        .map(|folder| {
            // An unreadable product still counts: its upload then says what's wrong with it.
            let product = load_cbor(&folder.join(PRODUCT)).ok();
            let field = |key| product.as_ref().and_then(|p| get(p, key));
            Found {
                source: text(field("product_source")).map(|s| s.to_uppercase()),
                captured: field("product_timestamp")
                    .and_then(number)
                    .filter(|t| *t > 0.0),
                bytes: image_bytes(&folder),
                folder,
            }
        })
        .collect();

    // Of several copies of one scan, the fullest; then newest first.
    let mut duplicates = 0;
    let mut kept: Vec<Found> = vec![];
    for scan in scans.drain(..) {
        let same = |k: &Found| {
            k.source.is_some()
                && k.source == scan.source
                && k.captured.is_some()
                && k.captured == scan.captured
        };
        match kept.iter_mut().find(|k| same(k)) {
            Some(copy) => {
                duplicates += 1;
                if scan.bytes > copy.bytes {
                    *copy = scan;
                }
            }
            None => kept.push(scan),
        }
    }
    kept.sort_by(|a, b| {
        let t = |s: &Found| s.captured.unwrap_or(f64::NEG_INFINITY);
        t(b).total_cmp(&t(a)).then_with(|| b.folder.cmp(&a.folder))
    });
    Ok((kept.into_iter().map(|s| s.folder).collect(), duplicates))
}

/// The bytes of the images in a folder (not its subfolders).
fn image_bytes(folder: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(folder) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let path = e.path();
            let ext = path
                .extension()
                .map(|x| x.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            IMAGE_EXTENSIONS.contains(&ext.as_str())
        })
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()).map(|m| m.len()))
        .sum()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::cli::parse_upload;
    use crate::metadata::build;

    /// A PNG with just its header: all the CLI reads of it.
    pub fn png(path: &Path, size: u32) {
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        bytes.extend(size.to_be_bytes());
        bytes.extend(size.to_be_bytes());
        bytes.extend([8, 0, 0, 0, 0, 0, 0, 0, 0]);
        fs::write(path, bytes).unwrap();
    }

    fn text(s: &str) -> Cbor {
        Cbor::Text(s.into())
    }

    /// The shape of a GK-2A LRIT product.cbor as SatDump writes it.
    pub fn product(size: u32) -> Cbor {
        let mut table: Vec<Cbor> = (0..256)
            .map(|c| {
                Cbor::Array(vec![
                    Cbor::Integer(c.into()),
                    Cbor::Float(330.05 - 0.6 * c as f64),
                ])
            })
            .collect();
        table.push(Cbor::Array(vec![
            Cbor::Integer(255.into()),
            Cbor::Float(f64::NAN),
        ]));
        let map = |pairs: Vec<(&str, Cbor)>| {
            Cbor::Map(pairs.into_iter().map(|(k, v)| (text(k), v)).collect())
        };
        map(vec![
            ("bit_depth", Cbor::Integer(8.into())),
            (
                "calibration",
                map(vec![
                    ("IR105", Cbor::Array(table)),
                    ("bits_for_calib", Cbor::Integer(8.into())),
                ]),
            ),
            (
                "images",
                Cbor::Array(vec![map(vec![
                    ("file", text("GK2A_IR105_20261206T144006Z.png")),
                    ("name", text("IR105")),
                    ("ifov_x", Cbor::Integer((-1).into())),
                ])]),
            ),
            ("instrument", text("ami")),
            ("product_source", text("GK-2A")),
            ("product_timestamp", Cbor::Integer(1796568006.into())),
            (
                "projection_cfg",
                map(vec![
                    ("type", text("geos")),
                    ("altitude", Cbor::Float(35786023.0)),
                    ("lon0", Cbor::Float(128.1999969482422)),
                    ("width", Cbor::Integer(size.into())),
                    ("height", Cbor::Integer(size.into())),
                    ("offset_x", Cbor::Float(-5511163.561)),
                    ("offset_y", Cbor::Float(5511163.561)),
                    ("scalar_x", Cbor::Float(5010.1487)),
                    ("scalar_y", Cbor::Float(-5010.1487)),
                    ("sweep_x", Cbor::Bool(false)),
                ]),
            ),
        ])
    }

    /// A SatDump scan folder inside a live-output pass folder, as SatDump lays them out.
    pub fn scan(root: &Path) -> PathBuf {
        let folder =
            root.join("2026-12-06_14-33_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A/2026-12-06_14-40-06");
        fs::create_dir_all(&folder).unwrap();
        let mut bytes = vec![];
        ciborium::into_writer(&product(2200), &mut bytes).unwrap();
        fs::write(folder.join(PRODUCT), bytes).unwrap();
        png(&folder.join("GK2A_IR105_20261206T144006Z.png"), 2200);
        png(
            &folder.join("ami_rgb_Clean_Longwave_IR_Window_Band.png"),
            2200,
        );
        png(
            &folder.join("ami_rgb_Clean_Longwave_IR_Window_Band_map.png"),
            2200,
        );
        folder
    }

    fn build_from(folder: &Path, extra: &[&str]) -> Result<crate::metadata::Upload> {
        let dir = folder.to_string_lossy().into_owned();
        build(&parse_upload(
            &[&["--satdump", dir.as_str()][..], extra].concat(),
        ))
    }

    #[test]
    fn folder_becomes_channels_calibration_geometry_and_overlay() {
        let root = tempfile::tempdir().unwrap();
        let up = build_from(&scan(root.path()), &[]).unwrap();
        let m = &up.metadata;
        assert_eq!(m["satellite"], json!({"norad_id": 43823}));
        assert_eq!(m["captured_at"], "2026-12-06T14:40:06Z");
        let ch = &m["channels"].as_array().unwrap()[..];
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0]["band"], "IR105");
        assert_eq!(ch[0]["bit_depth"], 8);
        let cal = &ch[0]["calibration"];
        assert_eq!(cal["type"], "table");
        assert_eq!(cal["unit"], "kelvin");
        assert_eq!(cal["table"].as_array().unwrap().len(), 256); // the NaN repeat is dropped
        assert_eq!(cal["table"][0], json!([0.0, 330.05]));
        let g = &m["geometry"];
        assert_eq!(g["disk_center_px"], json!([1099.5, 1099.5]));
        assert!((g["disk_radius_px"].as_f64().unwrap() - 1084.6).abs() < 0.1);
        assert_eq!(g["sweep"], "y");
        assert_eq!(g["sub_lon"], 128.2);
        assert_eq!(
            m["composites"],
            json!([{"file": "ami_rgb_Clean_Longwave_IR_Window_Band_map.png", "mode": "overlay"}])
        );
        assert_eq!(
            m["reception"],
            json!({"downlink": "LRIT", "frequency_hz": 1692140000})
        );
        assert_eq!(
            up.files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            [
                "GK2A_IR105_20261206T144006Z.png",
                "ami_rgb_Clean_Longwave_IR_Window_Band_map.png"
            ]
        );
    }

    #[test]
    fn flags_override_the_folder() {
        let root = tempfile::tempdir().unwrap();
        let m = build_from(
            &scan(root.path()),
            &["--sat-norad", "41836", "--sub-lon", "140.7"],
        )
        .unwrap()
        .metadata;
        assert_eq!(m["satellite"], json!({"norad_id": 41836}));
        assert_eq!(m["geometry"]["sub_lon"], 140.7);
        assert_eq!(m["geometry"]["disk_center_px"], json!([1099.5, 1099.5]));
    }

    #[test]
    fn resized_images_scale_the_geometry() {
        let root = tempfile::tempdir().unwrap();
        let folder = scan(root.path());
        png(&folder.join("GK2A_IR105_20261206T144006Z.png"), 1100);
        let g = build_from(&folder, &[]).unwrap().metadata["geometry"].clone();
        assert_eq!(g["disk_center_px"], json!([549.5, 549.5]));
        assert!((g["disk_radius_px"].as_f64().unwrap() - 542.3).abs() < 0.1);
    }

    #[test]
    fn calibration_unit_from_values() {
        let table = |pairs: &[(i64, f64)]| {
            Cbor::Array(
                pairs
                    .iter()
                    .map(|(c, v)| Cbor::Array(vec![Cbor::Integer((*c).into()), Cbor::Float(*v)]))
                    .collect(),
            )
        };
        assert_eq!(
            calibration_of(Some(&table(&[(0, 0.0), (255, 1.0)]))).unwrap()["unit"],
            "reflectance"
        );
        assert!(calibration_of(Some(&table(&[(0, 0.0), (255, 100.0)]))).is_none()); // percent? not guessed
        assert!(calibration_of(Some(&table(&[(0, 300.0)]))).is_none());
        assert!(calibration_of(Some(&text("nope"))).is_none());
    }

    #[test]
    fn long_tables_are_thinned_keeping_both_ends() {
        let pairs: Vec<Cbor> = (0..10000)
            .map(|c| {
                Cbor::Array(vec![
                    Cbor::Integer(c.into()),
                    Cbor::Float(200.0 + c as f64 / 100.0),
                ])
            })
            .collect();
        let cal = calibration_of(Some(&Cbor::Array(pairs))).unwrap();
        let t = cal["table"].as_array().unwrap();
        assert!(t.len() <= MAX_TABLE);
        assert_eq!(t[0][0], 0.0);
        assert_eq!(t.last().unwrap()[0], 9999.0);
    }

    #[test]
    fn missing_product_or_image() {
        let root = tempfile::tempdir().unwrap();
        let folder = scan(root.path());
        assert!(
            matches!(build_from(root.path(), &[]), Err(Error::Usage(m)) if m.contains("no product.cbor"))
        );
        fs::remove_file(folder.join("GK2A_IR105_20261206T144006Z.png")).unwrap();
        assert!(matches!(build_from(&folder, &[]), Err(Error::Usage(m)) if m.contains("isn't in")));
    }

    /// A minimal scan folder: `product.cbor` naming the satellite and time, and one image of `bytes`.
    fn small_scan(folder: &Path, source: &str, timestamp: i64, bytes: usize) {
        fs::create_dir_all(folder).unwrap();
        let product = Cbor::Map(vec![
            (text("product_source"), text(source)),
            (text("product_timestamp"), Cbor::Integer(timestamp.into())),
            (
                text("images"),
                Cbor::Array(vec![Cbor::Map(vec![
                    (text("file"), text("IR105.png")),
                    (text("name"), text("IR105")),
                ])]),
            ),
        ]);
        let mut out = vec![];
        ciborium::into_writer(&product, &mut out).unwrap();
        fs::write(folder.join(PRODUCT), out).unwrap();
        fs::write(folder.join("IR105.png"), vec![0u8; bytes]).unwrap();
    }

    #[test]
    fn finds_scans_below_newest_first_keeping_the_fullest_copy() {
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join("live_output");
        let pass1 = live.join("2026-12-06_14-33_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A");
        let pass2 = live.join("2026-12-06_14-50_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A");
        small_scan(&pass1.join("2026-12-06_14-40-06"), "GK-2A", 1796568006, 100);
        small_scan(&pass1.join("2026-12-06_14-50-06"), "GK-2A", 1796568606, 100); // partial copy
        small_scan(&pass2.join("2026-12-06_14-50-06"), "GK-2A", 1796568606, 500); // the full one
        small_scan(&pass2.join("2026-12-06_15-00-06"), "GK-2A", 1796569206, 100);
        small_scan(
            &live.join(".trash/2026-12-06_15-10-06"),
            "GK-2A",
            1796569806,
            100,
        ); // hidden: skipped

        let (scans, duplicates) = find_scans(root.path()).unwrap();
        assert_eq!(duplicates, 1);
        assert_eq!(
            scans,
            [
                pass2.join("2026-12-06_15-00-06"),
                pass2.join("2026-12-06_14-50-06"),
                pass1.join("2026-12-06_14-40-06")
            ]
        );
        // A scan folder is a scan, whatever is below it; a product.cbor file is too.
        let one = pass1.join("2026-12-06_14-40-06");
        assert_eq!(find_scans(&one).unwrap().0, std::slice::from_ref(&one));
        assert_eq!(
            find_scans(&one.join(PRODUCT)).unwrap().0,
            [one.join(PRODUCT)]
        );
    }

    #[test]
    fn searches_only_so_deep() {
        let root = tempfile::tempdir().unwrap();
        let mut deep = root.path().to_path_buf();
        for level in 0..SEARCH_DEPTH {
            deep = deep.join(format!("level{level}"));
        }
        small_scan(&deep, "GK-2A", 1796568006, 10); // exactly SEARCH_DEPTH levels down: found
        small_scan(&deep.join("a/b"), "GK-2A", 1796569006, 10);
        assert_eq!(find_scans(root.path()).unwrap().0, [deep.clone()]);
        assert!(find_scans(&root.path().join("missing")).is_err());
        let empty = tempfile::tempdir().unwrap();
        assert!(find_scans(empty.path()).unwrap().0.is_empty());
    }
}
