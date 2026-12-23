use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

pub struct RecordingLock {
	socket: UnixDatagram,
	path: PathBuf,
	_file: File,
}

impl RecordingLock {
	pub fn try_acquire() -> Result<Option<Self>> {
		let dir = runtime_dir()?;
		let path = dir.join("framr-recording.sock");
		let file = OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.mode(0o600)
			.custom_flags(libc::O_NOFOLLOW)
			.open(dir.join("framr-recording.pid"))
			.context("Failed to open recording lock")?;

		match file.try_lock() {
			Ok(()) => {}
			Err(TryLockError::WouldBlock) => {
				stop_recording(&path, &file)?;
				return Ok(None);
			}
			Err(TryLockError::Error(err)) => return Err(err).context("Failed to lock recording"),
		}

		remove_socket(&path)?;
		let signal = UnixDatagram::unbound()?;
		signal.set_nonblocking(true)?;
		let signal_path = path.clone();
		ctrlc::set_handler(move || {
			let _ = signal.send_to(&[0], &signal_path);
		})?;
		let socket =
			UnixDatagram::bind(&path).context("Failed to listen for recording stop requests")?;
		Ok(Some(Self {
			socket,
			path,
			_file: file,
		}))
	}

	pub fn wait(&self, timeout: Option<Duration>, wayland: Option<BorrowedFd<'_>>) -> Result<bool> {
		let mut fds = [
			libc::pollfd {
				fd: self.socket.as_raw_fd(),
				events: libc::POLLIN,
				revents: 0,
			},
			libc::pollfd {
				fd: wayland.map_or(-1, |fd| fd.as_raw_fd()),
				events: libc::POLLIN,
				revents: 0,
			},
		];
		let deadline = timeout
			.map(|timeout| {
				Instant::now()
					.checked_add(timeout)
					.ok_or_else(|| anyhow::anyhow!("Recording timeout is too large"))
			})
			.transpose()?;
		loop {
			let millis = deadline.map_or(-1, |deadline| {
				deadline
					.saturating_duration_since(Instant::now())
					.as_millis()
					.min(i32::MAX as u128) as i32
			});
			if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, millis) } >= 0 {
				if fds[0].revents & libc::POLLIN != 0 {
					return Ok(true);
				}
				if fds[1].revents != 0 || millis != i32::MAX {
					return Ok(false);
				}
			} else {
				let error = io::Error::last_os_error();
				if error.kind() != ErrorKind::Interrupted {
					return Err(error).context("Failed to wait for recording stop request");
				}
			}
		}
	}
}

impl Drop for RecordingLock {
	fn drop(&mut self) {
		let _ = remove_socket(&self.path);
	}
}

fn runtime_dir() -> Result<PathBuf> {
	if let Some(dir) = dirs::runtime_dir() {
		return Ok(dir);
	}
	let uid = unsafe { libc::geteuid() };
	let dir = std::env::temp_dir().join(format!("framr-{uid}"));
	match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
		Ok(()) => {}
		Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
		Err(err) => return Err(err).context("Failed to create FramR runtime directory"),
	}
	let metadata = std::fs::symlink_metadata(&dir)?;
	if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
		bail!("Unsafe FramR runtime directory: {}", dir.display());
	}
	Ok(dir)
}

fn remove_socket(path: &Path) -> io::Result<()> {
	match std::fs::remove_file(path) {
		Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
		result => result,
	}
}

fn stop_recording(path: &Path, file: &File) -> Result<()> {
	let sender = UnixDatagram::unbound()?;
	sender.set_nonblocking(true)?;
	let deadline = Instant::now() + Duration::from_secs(1);
	loop {
		match sender.send_to(&[0], path) {
			Ok(_) => {
				println!("Stopping recording");
				return Ok(());
			}
			Err(err)
				if matches!(
					err.kind(),
					ErrorKind::NotFound | ErrorKind::ConnectionRefused
				) =>
			{
				match file.try_lock() {
					Ok(()) => return Ok(()),
					Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
						std::thread::sleep(Duration::from_millis(10));
					}
					Err(TryLockError::WouldBlock) => {
						return Err(err).context("Recording stop socket never became available");
					}
					Err(TryLockError::Error(err)) => {
						return Err(err).context("Failed to probe recording lock");
					}
				}
			}
			Err(err) => return Err(err).context("Failed to stop recording"),
		}
	}
}
