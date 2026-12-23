use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tempfile::NamedTempFile;

use super::capture::resolve_output;
use crate::cli::Cli;

pub fn media_format<T: FromStr + Copy + PartialEq>(
	cli: &Cli,
	explicit: Option<T>,
	default: T,
	flag: &str,
) -> Result<T> {
	if cli.filename.is_some()
		&& let Some(ext) = resolve_output(cli, "", "")?.extension()
	{
		let ext = ext.to_string_lossy();
		let inferred = ext
			.parse()
			.map_err(|_| anyhow!("Unsupported output extension: .{ext}"))?;
		if explicit.is_some_and(|format| format != inferred) {
			bail!("Filename extension .{ext} conflicts with {flag}");
		}
		return Ok(inferred);
	}
	Ok(explicit.unwrap_or(default))
}

pub fn stage(destination: &Path, cli: &Cli) -> Result<NamedTempFile> {
	if cli.filename.is_some() && !cli.overwrite {
		match std::fs::symlink_metadata(destination) {
			Ok(_) => return Err(already_exists(destination)),
			Err(err) if err.kind() == ErrorKind::NotFound => {}
			Err(err) => {
				return Err(err)
					.with_context(|| format!("Failed to check {}", destination.display()));
			}
		}
	}
	let parent = destination
		.parent()
		.filter(|parent| !parent.as_os_str().is_empty())
		.unwrap_or_else(|| Path::new("."));
	std::fs::create_dir_all(parent)?;
	tempfile::Builder::new()
		.prefix(".framr-")
		.permissions(std::fs::Permissions::from_mode(0o666))
		.tempfile_in(parent)
		.with_context(|| format!("Failed to stage {}", destination.display()))
}

pub fn publish(mut file: NamedTempFile, destination: &Path, cli: &Cli) -> Result<PathBuf> {
	if cli.overwrite {
		file.persist(destination)
			.with_context(|| format!("Failed to save {}", destination.display()))?;
		return Ok(destination.to_path_buf());
	}

	let mut path = destination.to_path_buf();
	let stem = destination
		.file_stem()
		.ok_or_else(|| anyhow!("Missing output filename"))?;
	let mut suffix = 2u64;
	loop {
		match file.persist_noclobber(&path) {
			Ok(_) => return Ok(path),
			Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {
				if cli.filename.is_some() {
					return Err(already_exists(&path));
				}
				file = err.file;
				let mut name = OsString::from(stem);
				name.push(format!("_{suffix}"));
				suffix += 1;
				if let Some(ext) = destination.extension() {
					name.push(".");
					name.push(ext);
				}
				path.set_file_name(name);
			}
			Err(err) => {
				return Err(err.error)
					.with_context(|| format!("Failed to save {}", path.display()));
			}
		}
	}
}

fn already_exists(path: &Path) -> anyhow::Error {
	anyhow!(
		"{} already exists (use --overwrite to replace it)",
		path.display()
	)
}
