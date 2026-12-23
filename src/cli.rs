use clap::{Parser, Subcommand};
use libframr::{EncoderSpeed, H264Tune, OutputImageFormat, VideoEncoder};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
	name = "framr",
	version = concat!("v", env!("CARGO_PKG_VERSION")),
	disable_version_flag = true
)]
pub struct Cli {
	#[command(subcommand)]
	pub command: Option<Commands>,

	/// Screen to capture
	#[arg(short, long)]
	pub screen: Option<usize>,

	/// Version
	#[arg(short = 'v', long, action = clap::ArgAction::Version)]
	pub version: Option<bool>,

	/// List available screens
	#[arg(long)]
	pub screens: bool,

	#[cfg(feature = "annotations")]
	/// Select an area to capture
	#[arg(short, long)]
	pub area: bool,

	/// Reuse the last selected region
	#[arg(short, long)]
	pub last: bool,

	/// Delay before capturing, in seconds
	#[arg(short, long)]
	pub delay: Option<u64>,

	/// Copy to clipboard
	#[arg(short, long)]
	pub copy: bool,

	/// Output directory (defaults to current directory)
	#[arg(short, long)]
	pub output: Option<PathBuf>,

	/// Filename (e.g. "screenshot_%Y-%m-%d.png")
	#[arg(long)]
	pub filename: Option<String>,

	/// Screenshot format (png, jpeg, webp)
	#[arg(long, conflicts_with = "record")]
	pub format: Option<OutputImageFormat>,

	/// Replace an existing output file
	#[arg(long)]
	pub overwrite: bool,

	/// Include cursor in capture
	#[arg(long)]
	pub cursor: bool,

	/// Record video
	#[arg(short, long)]
	pub record: bool,

	/// Record all monitors
	#[arg(long, requires = "record", conflicts_with_all = ["screen", "last"])]
	#[cfg_attr(feature = "annotations", arg(conflicts_with = "area"))]
	pub all_screens: bool,

	/// Video encoder (h264/x264, av1/rav1, vp9)
	#[arg(long)]
	pub encoder: Option<VideoEncoder>,

	/// Container format (mp4, mkv/matroska, webm)
	#[arg(long)]
	pub container: Option<libframr::ContainerFormat>,

	/// Encoder backend (auto, software, vaapi, nvenc)
	#[arg(long)]
	pub encoder_backend: Option<libframr::EncoderBackend>,

	/// VAAPI render node (for example /dev/dri/renderD128)
	#[arg(long)]
	pub vaapi_device: Option<PathBuf>,

	/// Record system audio (optionally select a PipeWire output node by name)
	#[arg(long, requires = "record", num_args = 0..=1, default_missing_value = "")]
	pub audio: Option<String>,

	/// Record a microphone (optionally select a PipeWire input node by name)
	#[arg(long, requires = "record", num_args = 0..=1, default_missing_value = "")]
	pub mic: Option<String>,

	/// Recording bitrate in kbps
	#[arg(long)]
	pub bitrate: Option<u32>,

	/// Recording FPS
	#[arg(long)]
	pub fps: Option<u32>,

	/// Stop recording after this many seconds
	#[arg(long, requires = "record", value_parser = clap::value_parser!(u64).range(1..))]
	pub duration: Option<u64>,

	/// Recording keyframe interval in frames
	#[arg(long)]
	pub keyframe_interval: Option<u32>,

	/// Recording threads (0 for auto)
	#[arg(long)]
	pub threads: Option<u32>,

	/// H.264 tune preset (zerolatency, film, animation, grain, stillimage, fastdecode)
	#[arg(long)]
	pub tune: Option<H264Tune>,

	/// Encoder speed preset (ultrafast, superfast, veryfast, faster, fast, medium, slow, slower, veryslow, placebo)
	#[arg(long)]
	pub speed: Option<EncoderSpeed>,

	#[cfg(feature = "upload")]
	/// Upload screenshot (uses default uploader, or specify with -u <name>)
	#[arg(short = 'u', long, num_args = 0..=1, default_missing_value = "")]
	pub upload: Option<String>,

	#[cfg(feature = "upload")]
	/// Deeplink URI (framr://...)
	#[arg(value_parser = parse_framr_uri)]
	pub uri: Option<String>,

	/// Silence all notifications (overrides selective config settings)
	#[arg(long, global = true)]
	pub silent: bool,
}

#[cfg(feature = "upload")]
pub fn parse_framr_uri(arg: &str) -> Result<String, String> {
	if arg.starts_with("framr://") {
		Ok(arg.to_string())
	} else {
		Err("Positional arguments must be a valid framr:// URI".to_string())
	}
}

#[derive(Subcommand)]
pub enum Commands {
	#[cfg_attr(feature = "upload", doc = "Configure uploaders")]
	#[cfg_attr(not(feature = "upload"), doc = "Configure settings")]
	Config {
		#[command(subcommand)]
		action: Option<ConfigAction>,
	},
	/// Generate shell completions
	#[command(hide = true)]
	Completions {
		/// Shell to generate the completions for
		shell: clap_complete::Shell,
	},
	/// Generate man pages
	#[command(hide = true)]
	Man {
		/// Directory to write the man pages to
		#[arg(default_value = ".")]
		dir: PathBuf,
	},
	#[cfg(feature = "upload")]
	/// Upload a file or byte data from stdin
	Upload {
		/// Path to the file to upload (omit to read from stdin)
		file: Option<PathBuf>,

		/// Uploader to use (uses default if not specified)
		#[arg(short = 'u', long)]
		uploader: Option<String>,

		/// Filename to use for the upload
		#[arg(short = 'n', long)]
		filename: Option<String>,
	},
}

#[derive(Subcommand)]
pub enum ConfigAction {
	#[cfg(feature = "upload")]
	/// Import uploader from .sxcu/.iscu file or URL
	Import {
		/// Path to .sxcu/.iscu file or URL
		source: String,
	},
	#[cfg(feature = "upload")]
	/// List all configured uploaders
	List,
	#[cfg(feature = "upload")]
	/// Show detailed info about an uploader
	Show {
		/// Name or number of the uploader
		uploader: String,
	},
	#[cfg(feature = "upload")]
	/// Create a new uploader interactively
	Create,
	#[cfg(feature = "upload")]
	/// Edit an existing uploader interactively
	Edit {
		/// Name or number of the uploader (omitting prompts for selection)
		uploader: Option<String>,
	},
	#[cfg(feature = "upload")]
	/// Delete an uploader
	Delete {
		/// Name or number of the uploader (omitting prompts for selection)
		uploader: Option<String>,
	},
	#[cfg(feature = "upload")]
	/// Set the default uploader
	Default {
		/// Name or number of the uploader (omitting prompts for selection)
		uploader: Option<String>,
	},
	/// Set the default action
	Action {
		/// Name of the action (omitting prompts for selection)
		action: Option<String>,
	},
	/// Set the default capture method
	Capture {
		/// Name of the method (omitting prompts for selection)
		method: Option<String>,
	},
	#[cfg(feature = "upload")]
	/// Set the default upload sound path
	Sound {
		/// Path to the sound file (omitting prompts for selection)
		path: Option<String>,
	},
	/// Set the default screenshot image format (png, jpeg, webp)
	Format {
		/// Image format name (omitting prompts for selection)
		format: Option<String>,
	},
	/// Set the default screenshot image quality (1-100, only for jpeg)
	Quality {
		/// Image quality (1-100)
		quality: Option<u8>,
	},
	#[cfg_attr(feature = "upload", doc = "Register the framr:// protocol handler")]
	#[cfg_attr(
		not(feature = "upload"),
		doc = "Register the desktop entry used for KDE capture permissions"
	)]
	Protocol,
}
