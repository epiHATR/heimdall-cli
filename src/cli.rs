//! The command line: commands, flags and their help.

use clap::builder::{PossibleValuesParser, TypedValueParser};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

const EPILOG: &str = "\
examples:
  heimdall configure --api-key hmd_xxxxxxxx_xxxxxxxx      # save your key once
  heimdall satellites                                     # which satellites accept uploads
  heimdall upload --sat-norad 43823 --captured-at 2026-12-05T03:00Z IR105.png VI006.png --wait
  heimdall status 3f2a…                                    # follow one upload
  heimdall list                                           # your recent uploads";

const UPLOAD_ABOUT: &str = "Upload one capture: its channel images (preferred: the server renders every display mode \
from raw channels) or finished composite images, one per mode.";

const UPLOAD_EPILOG: &str = "\
channel files: FILE, FILE:BAND, FILE:WAVELENGTH or FILE:BAND:WAVELENGTH, e.g.
  IR105.png          band read from the file name (IR105, VI006, C13, B13, IR108, …)
  ch4.png:IR105      band given
  ch4.png:10.5       central wavelength in µm

exit status: 0 accepted (or published with --wait), 1 error, rejected or failed,
             2 bad options, 3 held for review";

#[derive(Parser, Debug)]
#[command(
    name = "heimdall",
    about = "Upload geostationary satellite captures from your ground station to Heimdall.",
    after_help = EPILOG,
    disable_version_flag = true,
    subcommand_value_name = "COMMAND",
    infer_long_args = true
)]
pub struct Cli {
    /// show the program's version number and exit
    #[arg(long)]
    pub version: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)] // parsed once per run
pub enum Command {
    /// upload one capture
    #[command(long_about = UPLOAD_ABOUT, after_help = UPLOAD_EPILOG, args_override_self = true, infer_long_args = true)]
    Upload(UploadArgs),
    /// show one upload's processing status
    #[command(args_override_self = true, infer_long_args = true)]
    Status(StatusArgs),
    /// list your recent uploads
    #[command(args_override_self = true, infer_long_args = true)]
    List(ListArgs),
    /// list the satellites open for contributions
    #[command(args_override_self = true, infer_long_args = true)]
    Satellites(SatellitesArgs),
    /// check your API key and show your account
    #[command(args_override_self = true, infer_long_args = true)]
    Whoami(WhoamiArgs),
    /// save your API key, server and upload defaults
    #[command(
        after_help = "example: heimdall configure --default sdr='RTL-SDR v4' --default station_lat=21.0 --default station_lon=105.8",
        args_override_self = true,
        infer_long_args = true
    )]
    Configure(ConfigureArgs),
    /// remove your saved API key, server and upload defaults from this computer
    #[command(
        long_about = LOGOUT_ABOUT,
        args_override_self = true,
        infer_long_args = true
    )]
    Logout(LogoutArgs),
}

const LOGOUT_ABOUT: &str = "Remove your saved API key, server and upload defaults: deletes the config file in use \
(.heimdall/config.json here if there is one, else ~/.heimdall/config.json, or $HEIMDALL_CONFIG). The key itself \
stays valid on the server: log in again any time with `heimdall configure --api-key KEY`.";

impl Command {
    pub fn common(&self) -> &Common {
        match self {
            Command::Upload(a) => &a.common,
            Command::Status(a) => &a.common,
            Command::List(a) => &a.common,
            Command::Satellites(a) => &a.common,
            Command::Whoami(a) => &a.common,
            Command::Configure(a) => &a.common,
            Command::Logout(a) => &a.common,
        }
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct Common {
    /// your API key (default: $HEIMDALL_API_KEY or the saved config)
    #[arg(
        long = "api-key",
        visible_alias = "apikey",
        value_name = "KEY",
        help_heading = "Connection"
    )]
    pub api_key: Option<String>,
    /// Heimdall server (default: $HEIMDALL_API_URL, the saved config, or https://api.geostationary.dev)
    #[arg(long, value_name = "URL", help_heading = "Connection")]
    pub api_url: Option<String>,
    /// print machine-readable JSON
    #[arg(long, help_heading = "Connection")]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct UploadArgs {
    #[command(flatten)]
    pub common: Common,

    // what --------------------------------------------------------------------------------------
    /// channel image files (PNG, JPEG, WebP, TIFF)
    #[arg(value_name = "CHANNEL", help_heading = "What")]
    pub files: Vec<String>,
    /// NORAD catalog number of the satellite, e.g. 43823 (see `heimdall satellites`)
    #[arg(long = "sat-norad", visible_aliases = ["sat", "norad"], value_name = "NORAD", help_heading = "What")]
    pub sat_norad: Option<i64>,
    /// UTC start of the scan, e.g. 2026-12-05T03:00:00Z
    #[arg(long, value_name = "TIME", help_heading = "What")]
    pub captured_at: Option<String>,
    /// UTC end of the scan (optional)
    #[arg(long, value_name = "TIME", help_heading = "What")]
    pub scan_end: Option<String>,
    /// a channel image (repeatable; same as giving the file as an argument)
    #[arg(
        long,
        short = 'c',
        value_name = "FILE[:BAND][:WAVELENGTH]",
        help_heading = "What"
    )]
    pub channel: Vec<String>,
    /// a finished image, one per mode (color, overlay, lrit-fd); instead of channels, or next to them for
    /// overlay; repeatable
    #[arg(long, value_name = "FILE:MODE", help_heading = "What")]
    pub composite: Vec<String>,
    /// the mode of a single --composite given without :MODE
    #[arg(long, value_name = "MODE", help_heading = "What")]
    pub mode: Option<String>,
    /// default: full_disk
    #[arg(long, value_parser = ["full_disk", "regional"], help_heading = "What")]
    pub image_type: Option<String>,
    /// default: CC-BY-4.0
    #[arg(long, value_parser = ["CC-BY-4.0", "CC-BY-SA-4.0", "CC0-1.0"], help_heading = "What")]
    pub license: Option<String>,
    /// bit depth of the channel images
    #[arg(
        long,
        value_parser = PossibleValuesParser::new(["8", "10", "12", "16"]).map(|s| s.parse::<i64>().unwrap()),
        help_heading = "What"
    )]
    pub bit_depth: Option<i64>,
    /// uncalibrated IR: cold_bright (decoded imagery, the default) or warm_bright (raw counts)
    #[arg(long, value_parser = ["cold_bright", "warm_bright"], help_heading = "What")]
    pub polarity: Option<String>,
    /// a SatDump scan folder (with product.cbor), or a folder above scans: searched 5 levels down, each scan
    /// found is uploaded, newest first. Sends each scan's channels with their calibration and exact
    /// geometry, plus its *_map.png as the overlay; time and satellite come from the folder. Default: the
    /// current folder, when no image files, --composite or --metadata are given
    #[arg(long, value_name = "DIR", help_heading = "What")]
    pub satdump: Option<PathBuf>,
    /// start from a metadata document (for fields without a flag, e.g. calibration); its files are read
    /// from the same folder
    #[arg(long, value_name = "FILE.json", help_heading = "What")]
    pub metadata: Option<String>,

    // geometry ----------------------------------------------------------------------------------
    /// sub-satellite longitude
    #[arg(long, value_name = "DEG", allow_negative_numbers = true, help_heading = GEOMETRY)]
    pub sub_lon: Option<f64>,
    /// Earth disk centre in pixels
    #[arg(long, value_name = "X,Y", help_heading = GEOMETRY)]
    pub disk_center: Option<String>,
    /// Earth disk radius in pixels
    #[arg(long, value_name = "PX", help_heading = GEOMETRY)]
    pub disk_radius: Option<f64>,

    // reception ---------------------------------------------------------------------------------
    /// e.g. LRIT, HRIT, GRB
    #[arg(long, value_name = "NAME", help_heading = RECEPTION)]
    pub downlink: Option<String>,
    /// e.g. 1692.14M
    #[arg(long, value_name = "HZ", help_heading = RECEPTION)]
    pub frequency: Option<String>,
    /// e.g. 2.4M
    #[arg(long, value_name = "HZ", help_heading = RECEPTION)]
    pub sample_rate: Option<String>,
    /// e.g. 293883 or 293.9k
    #[arg(long, value_name = "SPS", help_heading = RECEPTION)]
    pub symbol_rate: Option<String>,
    /// e.g. BPSK
    #[arg(long, value_name = "NAME", help_heading = RECEPTION)]
    pub modulation: Option<String>,
    #[arg(long, value_name = "DB", allow_negative_numbers = true, help_heading = RECEPTION)]
    pub snr_db: Option<f64>,
    /// bit error rate, 0–1
    #[arg(long, value_name = "RATE", help_heading = RECEPTION)]
    pub ber: Option<f64>,
    /// e.g. "SatDump 1.2.2"
    #[arg(long, value_name = "NAME", help_heading = RECEPTION)]
    pub decoder: Option<String>,
    /// e.g. "RTL-SDR v4"
    #[arg(long, value_name = "NAME", help_heading = RECEPTION)]
    pub sdr: Option<String>,
    /// e.g. "1.2 m dish"
    #[arg(long, value_name = "NAME", help_heading = RECEPTION)]
    pub antenna: Option<String>,
    /// link to an I/Q recording
    #[arg(long, value_name = "URL", help_heading = RECEPTION)]
    pub iq_url: Option<String>,
    #[arg(long, value_name = "TEXT", help_heading = RECEPTION)]
    pub notes: Option<String>,

    // station -----------------------------------------------------------------------------------
    #[arg(long, value_name = "DEG", allow_negative_numbers = true, help_heading = STATION)]
    pub station_lat: Option<f64>,
    #[arg(long, value_name = "DEG", allow_negative_numbers = true, help_heading = STATION)]
    pub station_lon: Option<f64>,
    #[arg(long, value_name = "NAME", help_heading = STATION)]
    pub station_name: Option<String>,

    // run ---------------------------------------------------------------------------------------
    /// wait until processing finishes and report the outcome
    #[arg(long, help_heading = "Run")]
    pub wait: bool,
    /// how long --wait waits (default 600)
    #[arg(long, value_name = "S", default_value_t = 600, help_heading = "Run")]
    pub timeout: u64,
    #[arg(long, default_value_t = 2.0, hide = true)]
    pub poll: f64,
    /// show what would be sent, send nothing
    #[arg(long, help_heading = "Run")]
    pub dry_run: bool,
}

const GEOMETRY: &str = "Geometry (normally detected; needed for regional images)";
const RECEPTION: &str = "Reception (optional, shown with your image)";
const STATION: &str = "Station (optional; stored rounded to 0.1°)";

#[derive(Args, Debug)]
pub struct StatusArgs {
    #[command(flatten)]
    pub common: Common,
    /// the contribution id printed by `heimdall upload`
    pub id: String,
    /// wait until processing finishes
    #[arg(long)]
    pub wait: bool,
    #[arg(long, value_name = "S", default_value_t = 600)]
    pub timeout: u64,
    #[arg(long, default_value_t = 2.0, hide = true)]
    pub poll: f64,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    #[command(flatten)]
    pub common: Common,
    /// how many (default 20, max 200)
    #[arg(long, default_value_t = 20)]
    pub limit: i64,
    /// only uploads with this status
    #[arg(long, value_parser = ["failed", "flagged", "processing", "published", "received", "rejected"])]
    pub status: Option<String>,
}

#[derive(Args, Debug)]
pub struct SatellitesArgs {
    #[command(flatten)]
    pub common: Common,
    /// include satellites closed to new uploads
    #[arg(long)]
    pub all: bool,
}

#[derive(Args, Debug)]
pub struct WhoamiArgs {
    #[command(flatten)]
    pub common: Common,
}

#[derive(Args, Debug)]
pub struct ConfigureArgs {
    #[command(flatten)]
    pub common: Common,
    /// preset an upload option (antenna, bit_depth, decoder, downlink, frequency, image_type, license,
    /// modulation, polarity, sample_rate, sat_norad, sdr, station_lat, station_lon, station_name, symbol_rate)
    #[arg(long, value_name = "KEY=VALUE")]
    pub default: Vec<String>,
    /// remove a saved setting
    #[arg(long, value_name = "KEY")]
    pub unset: Vec<String>,
    /// save to .heimdall/config.json in the current folder, which then overrides ~/.heimdall/config.json
    /// whenever heimdall runs here
    #[arg(long)]
    pub local: bool,
}

#[derive(Args, Debug)]
pub struct LogoutArgs {
    #[command(flatten)]
    pub common: Common,
    /// remove every config file heimdall reads: this folder's, ~/.heimdall/config.json, the old
    /// ~/.config/heimdall/config.json and $HEIMDALL_CONFIG
    #[arg(long)]
    pub all: bool,
}

/// The flags as a test would type them after `heimdall upload`.
#[cfg(test)]
pub fn parse_upload(argv: &[&str]) -> UploadArgs {
    let cli = Cli::try_parse_from(["heimdall", "upload"].iter().chain(argv)).unwrap();
    match cli.command {
        Some(Command::Upload(a)) => a,
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn aliases_negative_numbers_and_repeats() {
        let a = parse_upload(&[
            "--sat",
            "43823",
            "--station-lon",
            "-75.5",
            "--sat-norad",
            "41836",
            "--apikey",
            "k",
        ]);
        assert_eq!(a.sat_norad, Some(41836)); // the last one wins, as with argparse
        assert_eq!(a.station_lon, Some(-75.5));
        assert_eq!(a.common.api_key.as_deref(), Some("k"));
        assert_eq!(parse_upload(&["--norad", "1"]).sat_norad, Some(1));
    }
}
