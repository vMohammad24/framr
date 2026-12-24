use anyhow::Result;
use clap::Parser;
use libframr::FramrConnection;
use std::io::{BufWriter, Write};

mod app;
mod cli;
mod config;
mod pidfile;
#[cfg(feature = "annotations")]
mod selection;
#[cfg(feature = "upload")]
mod sound;
#[cfg(feature = "upload")]
mod upload;
mod utils;

use crate::app::capture::{CaptureImage, capture, encode_capture, get_capture_path};
#[cfg(feature = "upload")]
use crate::app::handle_upload;
use crate::app::record::record;
use crate::app::resolve_action;
use crate::cli::{Cli, Commands, ConfigAction};
use crate::config::{AppConfig, DefaultAction, NotificationKind};
use crate::utils::clipboard::{copy_file_uri, copy_to_clipboard};
use crate::utils::notify::{NotificationImage, send_notification};

fn main() -> std::process::ExitCode {
	#[cfg(feature = "upload")]
	#[expect(deprecated, reason = "Keep the TLS provider used before ureq 3.6")]
	let _ = rustls::crypto::ring::default_provider().install_default();

	let cli = Cli::parse();
	let cfg = config::load_config().ok();
	let silent = cli.silent
		|| cfg
			.as_ref()
			.is_some_and(|cfg| cfg.notification_is_silent(NotificationKind::Error));

	match run(cli, cfg) {
		Ok(()) => std::process::ExitCode::SUCCESS,
		Err(e) => {
			eprintln!("Error: {e:#}");
			if e.to_string() != "Selection cancelled" {
				let _ = send_notification("framr error", &format!("{e:#}"), None, silent);
			}
			std::process::ExitCode::FAILURE
		}
	}
}

fn run(cli: Cli, cfg: Option<AppConfig>) -> Result<()> {
	#[cfg(feature = "upload")]
	if let Some(ref uri) = cli.uri {
		return config::import_uploader(uri, cli.silent);
	}

	match cli.command {
		Some(Commands::Config { action }) => {
			return match action {
				#[cfg(feature = "upload")]
				Some(ConfigAction::Import { source }) => config::import_uploader(&source, true),
				#[cfg(feature = "upload")]
				Some(ConfigAction::List) => config::list_uploaders(),
				#[cfg(feature = "upload")]
				Some(ConfigAction::Show { uploader }) => config::show_uploader(&uploader),
				#[cfg(feature = "upload")]
				Some(ConfigAction::Create) => config::create_uploader(),
				#[cfg(feature = "upload")]
				Some(ConfigAction::Edit { uploader }) => config::edit_uploader(uploader.as_deref()),
				#[cfg(feature = "upload")]
				Some(ConfigAction::Delete { uploader }) => config::delete_uploader(uploader.as_deref()),
				#[cfg(feature = "upload")]
				Some(ConfigAction::Default { uploader }) => config::set_default_uploader(uploader.as_deref()),
				Some(ConfigAction::Action { action }) => {
					config::set_default_action(action.as_deref())
				}
				Some(ConfigAction::Capture { method }) => {
					config::set_default_capture(method.as_deref())
				}
				#[cfg(feature = "upload")]
				Some(ConfigAction::Sound { path }) => config::set_default_sound(path.as_deref()),
				Some(ConfigAction::Format { format }) => {
					config::set_default_format(format.as_deref())
				}
				Some(ConfigAction::Quality { quality }) => config::set_image_quality(quality),
				Some(ConfigAction::Protocol) => config::register_protocol_handler(),
				None => config::run_config_wizard(),
			};
		}
		Some(Commands::Completions { shell }) => {
			use clap::CommandFactory;
			clap_complete::generate(shell, &mut Cli::command(), "framr", &mut std::io::stdout());
			return Ok(());
		}
		Some(Commands::Man { ref dir }) => {
			use clap::CommandFactory;
			std::fs::create_dir_all(dir)?;
			clap_mangen::generate_to(Cli::command(), dir)?;
			return Ok(());
		}
		#[cfg(feature = "upload")]
		Some(Commands::Upload {
			ref file,
			ref uploader,
			ref filename,
		}) => {
			return handle_upload(
				&cli,
				file.as_ref(),
				uploader.as_deref(),
				filename.as_deref(),
			);
		}
		None => {}
	}

	if cli.screens {
		let conn = FramrConnection::new()?;
		for (i, output) in conn.get_all_outputs()?.iter().enumerate() {
			println!("{}: {}", i, output);
		}
		return Ok(());
	}

	let action = resolve_action(&cli, cfg.as_ref());
	#[cfg(feature = "upload")]
	let is_upload_action = action == DefaultAction::Upload || action == DefaultAction::UploadAndCopy;

	#[cfg(not(feature = "upload"))]
	let is_upload_action = false;

	let (image_opt, path, filename) = if cli.record {
		let Some((path, filename)) = record(&cli, cfg.as_ref(), is_upload_action)? else {
			return Ok(());
		};
		(None, path, filename)
	} else {
		let (image, region, cached_windows, format) = capture(&cli, cfg.as_ref())?;
		let (path, filename) =
			get_capture_path(&cli, cfg.as_ref(), region, cached_windows, format)?;
		(Some((image, format)), path, filename)
	};

	let is_image = image_opt.is_some();
	let quality = cfg.as_ref().and_then(|c| c.image_quality).unwrap_or(90);
	let mime_type = image_opt
		.as_ref()
		.map_or("application/octet-stream", |(_, format)| format.mime_type());
	let bytes_opt = image_opt
		.as_ref()
		.filter(|_| action != DefaultAction::Save)
		.map(|(image, format)| {
			let (width, height) = image.dimensions();
			let mut bytes = Vec::with_capacity((width as usize * height as usize).max(65536));
			encode_capture(image, *format, quality, &mut bytes)?;
			Ok::<_, anyhow::Error>(bytes)
		})
		.transpose()?;
	let notif_image = image_opt.as_ref().map(|(image, _)| match image {
		CaptureImage::Rgba(image) => NotificationImage::Rgba(image),
		CaptureImage::Rows(rows) => NotificationImage::Rows(rows),
	});

	#[cfg(not(feature = "upload"))]
	let _ = filename;

	#[cfg(feature = "upload")]
	let payload = match &bytes_opt {
		Some(b) => upload::UploadPayload::Bytes {
			bytes: b,
			mime_type,
		},
		None => upload::UploadPayload::File(&path),
	};

	match action {
		#[cfg(feature = "upload")]
		DefaultAction::Upload | DefaultAction::UploadAndCopy => {
			let uploader_name = cli.upload.as_deref().filter(|s| !s.is_empty());
			let url = upload::upload(payload, uploader_name, &filename)?;
			println!("{}", url);

			if action == DefaultAction::UploadAndCopy {
				copy_to_clipboard(url.as_bytes(), "text/plain;charset=utf-8")?;
			}

			send_notification(
				"Upload Successful",
				&url,
				notif_image,
				cli.silent
					|| cfg
						.as_ref()
						.is_some_and(|cfg| cfg.notification_is_silent(NotificationKind::Upload)),
			)?;

			if let Some(cfg) = &cfg {
				let _ = sound::play_sound(&cfg.upload_sound);
			}

			if !is_image && cli.output.is_none() {
				let _ = std::fs::remove_file(&path);
			}
		}
		DefaultAction::Copy => {
			if is_image {
				if let Some(ref bytes) = bytes_opt {
					copy_to_clipboard(bytes, mime_type)?;
					send_notification(
						"Copied to Clipboard",
						"Screenshot copied to clipboard",
						notif_image,
						cli.silent
							|| cfg.as_ref().is_some_and(|cfg| {
								cfg.notification_is_silent(NotificationKind::Image)
							}),
					)?;
				}
			} else {
				copy_file_uri(&path)?;
				send_notification(
					"Recording Copied",
					"The recording file was copied to your clipboard",
					None,
					cli.silent
						|| cfg
							.as_ref()
							.is_some_and(|cfg| cfg.notification_is_silent(NotificationKind::Video)),
				)?;
			}
		}
		DefaultAction::Save | DefaultAction::SaveAndCopy => {
			let write_capture = |sink: &mut dyn Write| -> Result<()> {
				if let Some(bytes) = &bytes_opt {
					sink.write_all(bytes)?;
				} else if let Some((image, format)) = &image_opt {
					encode_capture(image, *format, quality, &mut *sink)?;
				} else {
					anyhow::bail!("Only screenshots can be written to stdout");
				}
				sink.flush()?;
				Ok(())
			};

			if path.as_os_str() == "-" {
				write_capture(&mut BufWriter::new(std::io::stdout().lock()))?;
				if let Some(bytes) = &bytes_opt {
					copy_to_clipboard(bytes, mime_type)?;
				}
				return Ok(());
			}
			let path = if is_image {
				let mut file = app::output::stage(&path, &cli)?;
				write_capture(&mut BufWriter::new(&mut file))?;
				app::output::publish(file, &path, &cli)?
			} else {
				path
			};

			println!("{}", path.display());

			let copied = action == DefaultAction::SaveAndCopy;
			if copied {
				match &bytes_opt {
					Some(bytes) => copy_to_clipboard(bytes, mime_type)?,
					None => copy_file_uri(&path)?,
				}
			}

			let title = match (is_image, copied) {
				(true, true) => "Screenshot Saved & Copied",
				(true, false) => "Screenshot Saved",
				(false, true) => "Recording Saved & Copied",
				(false, false) => "Recording Saved",
			};
			send_notification(
				title,
				&path.to_string_lossy(),
				notif_image,
				cli.silent
					|| cfg.as_ref().is_some_and(|cfg| {
						cfg.notification_is_silent(if is_image {
							NotificationKind::Image
						} else {
							NotificationKind::Video
						})
					}),
			)?;
		}
	}

	Ok(())
}
