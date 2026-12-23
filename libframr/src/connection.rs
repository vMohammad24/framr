use crate::RecordingConfig;
use crate::backend::kde::KdeBackend;
use crate::backend::wlr::WlrBackend;
use crate::backend::{CaptureBackend, RecordingHandle};
use crate::output::{BgraImage, LogicalRegion, OutputInfo};
use anyhow::Result;
use image::RgbaImage;

pub struct FramrConnection {
	backend: Box<dyn CaptureBackend>,
}

impl FramrConnection {
	pub fn new() -> Result<Self> {
		match WlrBackend::new() {
			Ok(backend) => {
				return Ok(Self {
					backend: Box::new(backend),
				});
			}
			Err(e) => {
				if let Some(crate::error::FramrError::ProtocolNotSupported(_)) =
					e.downcast_ref::<crate::error::FramrError>()
				{
					if let Ok(backend) = KdeBackend::new() {
						return Ok(Self {
							backend: Box::new(backend),
						});
					}
				} else {
					return Err(e);
				}
			}
		}

		anyhow::bail!("No supported screen capture backend found. (Checked: wlroots, KDE KWin)")
	}

	pub fn get_all_outputs(&self) -> Result<Vec<OutputInfo>> {
		self.backend.get_outputs()
	}

	pub fn get_output(&self, index: usize) -> Result<OutputInfo> {
		let outputs = self.backend.get_outputs()?;
		outputs
			.get(index)
			.cloned()
			.ok_or_else(|| crate::error::FramrError::OutputNotFound(index).into())
	}

	pub fn screenshot_output(
		&self,
		output: &OutputInfo,
		include_cursor: bool,
	) -> Result<RgbaImage> {
		self.backend.capture_output(output, None, include_cursor)
	}

	pub fn screenshot_output_rows(
		&self,
		output: &OutputInfo,
		include_cursor: bool,
	) -> Result<Option<crate::ScreenshotRows>> {
		self.backend
			.capture_output_rows(output, None, include_cursor)
	}

	pub fn screenshot_region_rows(
		&self,
		region: &LogicalRegion,
		include_cursor: bool,
	) -> Result<Option<crate::ScreenshotRows>> {
		let outputs = self.backend.get_outputs()?;
		if let Some(output) = outputs.iter().find(|output| output.contains(region)) {
			return self
				.backend
				.capture_output_rows(output, Some(*region), include_cursor);
		}
		Ok(None)
	}

	pub fn screenshot_all_rows(
		&self,
		include_cursor: bool,
	) -> Result<Option<crate::ScreenshotRows>> {
		self.backend.capture_all_rows(include_cursor)
	}

	pub fn screenshot_each_output_bgra(
		&self,
		include_cursor: bool,
	) -> Result<Vec<(OutputInfo, BgraImage)>> {
		self.backend.capture_each_output_bgra(include_cursor)
	}

	pub fn screenshot_region(
		&self,
		region: &LogicalRegion,
		include_cursor: bool,
	) -> Result<RgbaImage> {
		self.backend.capture_region(region, include_cursor)
	}

	pub fn screenshot_all(&self, include_cursor: bool) -> Result<RgbaImage> {
		self.backend.capture_all_outputs(include_cursor)
	}

	pub fn start_recording(
		&self,
		output: &OutputInfo,
		region: Option<LogicalRegion>,
		include_cursor: bool,
		output_path: std::path::PathBuf,
		recording_config: RecordingConfig,
	) -> Result<RecordingHandle> {
		self.backend.start_recording(
			output,
			region,
			include_cursor,
			output_path,
			recording_config,
		)
	}

	pub fn start_recording_all(
		&self,
		include_cursor: bool,
		output_path: std::path::PathBuf,
		recording_config: RecordingConfig,
	) -> Result<RecordingHandle> {
		self.backend
			.start_recording_all(include_cursor, output_path, recording_config)
	}

	pub fn start_recording_region(
		&self,
		region: &LogicalRegion,
		include_cursor: bool,
		output_path: std::path::PathBuf,
		recording_config: RecordingConfig,
	) -> Result<RecordingHandle> {
		self.backend
			.start_recording_region(region, include_cursor, output_path, recording_config)
	}
}
