use anyhow::Result;
use image::RgbaImage;
use libframr::{FramrConnection, LogicalRegion, OutputImageFormat};
use std::fmt::Write as _;
use std::path::PathBuf;

use crate::cli::Cli;
use crate::config::{AppConfig, DefaultCaptureMethod};
#[cfg(feature = "annotations")]
use crate::selection;
#[cfg(feature = "annotations")]
use crate::selection::window::{Window, get_window_at_pos, get_windows};

#[cfg(not(feature = "annotations"))]
pub struct Window;

pub enum CaptureImage {
	Rgba(RgbaImage),
	Rows(libframr::ScreenshotRows),
}

impl CaptureImage {
	fn from_rows(
		format: OutputImageFormat,
		rows: impl FnOnce() -> Result<Option<libframr::ScreenshotRows>>,
		image: impl FnOnce() -> Result<RgbaImage>,
	) -> Result<Self> {
		if format == OutputImageFormat::Png
			&& let Some(rows) = rows()?
		{
			Ok(Self::Rows(rows))
		} else {
			Ok(Self::Rgba(image()?))
		}
	}

	pub fn dimensions(&self) -> (u32, u32) {
		match self {
			Self::Rgba(image) => image.dimensions(),
			Self::Rows(rows) => rows.dimensions(),
		}
	}
}

pub fn resolve_output(cli: &Cli, default_pattern: &str, default_ext: &str) -> Result<PathBuf> {
	let pattern = cli.filename.as_deref().unwrap_or(default_pattern);
	let mut filename = String::new();
	write!(filename, "{}", chrono::Local::now().format(pattern))
		.map_err(|_| anyhow::anyhow!("Invalid filename pattern: {pattern}"))?;

	let mut path = PathBuf::from(filename);
	if path.extension().is_none() {
		path.set_extension(default_ext);
	}
	Ok(path)
}

pub fn capture(
	cli: &Cli,
	cfg: Option<&AppConfig>,
) -> Result<(
	CaptureImage,
	Option<LogicalRegion>,
	Option<Vec<Window>>,
	OutputImageFormat,
)> {
	if let Some(secs) = cli.delay {
		std::thread::sleep(std::time::Duration::from_secs(secs));
	}

	let image_format = crate::app::output::media_format(
		cli,
		cli.format,
		cfg.and_then(|c| c.image_format).unwrap_or_default(),
		"--format",
	)?;

	#[cfg(feature = "annotations")]
	let (area, area_method) = (cli.area, Some(DefaultCaptureMethod::Area));
	#[cfg(not(feature = "annotations"))]
	let (area, area_method) = (false, Some(DefaultCaptureMethod::Full));

	let (method, screen) = if area {
		(area_method, None)
	} else if let Some(s) = cli.screen {
		(Some(DefaultCaptureMethod::Screen), Some(s))
	} else if let Some(cfg) = cfg {
		(
			cfg.default_capture.or(Some(DefaultCaptureMethod::Full)),
			cfg.default_screen,
		)
	} else {
		(Some(DefaultCaptureMethod::Full), None)
	};

	let (image, region, cached_windows) = if cli.last {
		let conn = FramrConnection::new()?;
		let r = crate::app::load_last_region()?;
		(
			CaptureImage::from_rows(
				image_format,
				|| conn.screenshot_region_rows(&r, cli.cursor),
				|| conn.screenshot_region(&r, cli.cursor),
			)?,
			Some(r),
			None,
		)
	} else {
		match method {
			#[cfg(feature = "annotations")]
			Some(DefaultCaptureMethod::Area) => {
				let selection_cfg = cfg.map(|c| c.selection).unwrap_or_default();
				let ui = selection::SelectionUI::new(selection_cfg, cli.cursor)?;
				let (r, img, windows) = ui
					.run(true, None)?
					.ok_or_else(|| anyhow::anyhow!("Selection cancelled"))?;
				let img = img.ok_or_else(|| anyhow::anyhow!("Failed to capture image"))?;
				crate::app::save_last_region(&r);
				(CaptureImage::Rgba(img), Some(r), Some(windows))
			}
			Some(DefaultCaptureMethod::Screen) => {
				let conn = FramrConnection::new()?;
				let screen_num = screen.unwrap_or(0);
				let output = conn.get_output(screen_num)?;
				(
					CaptureImage::from_rows(
						image_format,
						|| conn.screenshot_output_rows(&output, cli.cursor),
						|| conn.screenshot_output(&output, cli.cursor),
					)?,
					None,
					None,
				)
			}
			_ => {
				let conn = FramrConnection::new()?;
				(
					CaptureImage::from_rows(
						image_format,
						|| conn.screenshot_all_rows(cli.cursor),
						|| conn.screenshot_all(cli.cursor),
					)?,
					None,
					None,
				)
			}
		}
	};

	Ok((image, region, cached_windows, image_format))
}

pub fn encode_capture(
	image: &CaptureImage,
	image_format: OutputImageFormat,
	quality: u8,
	writer: impl std::io::Write,
) -> Result<()> {
	use image::ImageEncoder;

	let image = match image {
		CaptureImage::Rgba(image) => image,
		CaptureImage::Rows(rows) => {
			use std::io::Write;
			let (width, height) = rows.dimensions();
			let mut encoder = png::Encoder::new(writer, width, height);
			encoder.set_color(png::ColorType::Rgba);
			encoder.set_compression(png::Compression::Fastest);
			let mut encoder = encoder.write_header()?;
			let mut stream = encoder.stream_writer_with_size(64 * 1024)?;
			const STRIP_ROWS: u32 = 32;
			let row_size = width as usize * 4;
			let mut strip = vec![0; row_size * height.min(STRIP_ROWS) as usize];
			for y in (0..height).step_by(STRIP_ROWS as usize) {
				let count = (height - y).min(STRIP_ROWS);
				let len = row_size * count as usize;
				rows.read_rows(y, &mut strip[..len])?;
				rows.release_rows(y, count);
				stream.write_all(&strip[..len])?;
			}
			rows.release_resident_pages();
			stream.finish()?;
			encoder.finish()?;
			return Ok(());
		}
	};

	match image_format {
		OutputImageFormat::Png => {
			image::codecs::png::PngEncoder::new(writer).write_image(
				image.as_raw(),
				image.width(),
				image.height(),
				image::ColorType::Rgba8.into(),
			)?;
		}
		OutputImageFormat::Jpeg => {
			image::codecs::jpeg::JpegEncoder::new_with_quality(writer, quality)
				.encode_image(image)?;
		}
		OutputImageFormat::WebP => {
			image::codecs::webp::WebPEncoder::new_lossless(writer).write_image(
				image.as_raw(),
				image.width(),
				image.height(),
				image::ColorType::Rgba8.into(),
			)?;
		}
	}
	Ok(())
}

pub fn get_capture_path(
	cli: &Cli,
	_cfg: Option<&AppConfig>,
	region: Option<LogicalRegion>,
	cached_windows: Option<Vec<Window>>,
	image_format: OutputImageFormat,
) -> Result<(PathBuf, String)> {
	let ext = image_format.extension();
	#[cfg(feature = "annotations")]
	let needs_windows = region.is_some()
		&& cli.output.as_deref() != Some(std::path::Path::new("-"))
		&& cli
			.filename
			.as_deref()
			.is_none_or(|p| p.contains("{window}"));
	#[cfg(feature = "annotations")]
	let windows = if !needs_windows {
		Vec::new()
	} else if let Some(w) = cached_windows {
		w
	} else {
		get_windows().unwrap_or_default()
	};
	#[cfg(feature = "annotations")]
	let active_window = region
		.and_then(|r| get_window_at_pos((r.position.x as f64, r.position.y as f64), &windows));
	#[cfg(not(feature = "annotations"))]
	let active_window: Option<usize> = {
		let _ = (region, cached_windows);
		None
	};
	let default = if active_window.is_some() {
		format!("{{window}}_%Y-%m-%d_%H-%M-%S.{}", ext)
	} else {
		format!("screenshot_%Y-%m-%d_%H-%M-%S.{}", ext)
	};
	let filename = resolve_output(cli, &default, ext)?
		.to_string_lossy()
		.to_string();
	#[cfg(feature = "annotations")]
	let filename = match active_window {
		Some(i) => filename.replace("{window}", &windows[i].title.replace("/", "_")),
		None => filename,
	};
	let path = match &cli.output {
		Some(dir) if dir.as_os_str() == "-" => PathBuf::from("-"),
		Some(dir) => dir.join(&filename),
		None => PathBuf::from(&filename),
	};
	Ok((path, filename))
}
