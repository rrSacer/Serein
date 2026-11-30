//! Native Sunshine host + Moonlight Streaming Core receiver. QUIC carries only
//! authenticated session setup; all video/audio uses the actual GameStream protocol.
//! The GPL Moonlight adapter is a separately distributed executable, never linked
//! into the Rust application. Decoded YUV planes go to the existing in-panel renderer.
mod host;
mod protocol;
mod viewer;
pub use host::run_host;
pub use viewer::run_viewer;

use std::{
	fs::{self, DirBuilder, OpenOptions},
	io::Write,
	os::unix::fs::{DirBuilderExt, OpenOptionsExt},
	path::{Path, PathBuf},
	process::Stdio,
};
use tokio::process::{Child, Command};

/// Whether this installation contains the native media runtime. Ordinary upstream
/// packages retain the explicitly labeled legacy path until packaged with the engine.
pub fn available() -> bool {
	static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
	*AVAILABLE.get_or_init(|| {
		runtime_file("moonlight/launch").is_ok() && runtime_file("sunshine/AppRun").is_ok()
	})
}

/// Engine dispatch is explicit; old QUIC invitations remain usable as legacy sessions.
pub fn is_gamestream_link(link: &str) -> bool {
	url::Url::parse(link).is_ok_and(|url| {
		url.query_pairs()
			.any(|(key, value)| key == "engine" && value == "gamestream")
	})
}

fn runtime_file(relative: &str) -> Result<PathBuf, String> {
	let exe = std::env::current_exe().map_err(|_| "Could not locate the Serein installation")?;
	let path = exe
		.parent()
		.ok_or("Missing Serein installation directory")?
		.join("runtime")
		.join(relative);
	if !path.is_file() {
		return Err("Native Sunshine/Moonlight components are missing. Install the complete Serein package.".into());
	}
	Ok(path)
}
fn command(path: &Path) -> Command {
	let mut command = Command::new(path);
	command
		.kill_on_drop(true)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	command
}
fn random_hex() -> Result<String, String> {
	let mut bytes = [0; 16];
	getrandom::fill(&mut bytes).map_err(|_| "System randomness unavailable")?;
	Ok(bytes.iter().map(|v| format!("{v:02x}")).collect())
}
struct PrivateDirectory(PathBuf);
impl PrivateDirectory {
	fn new() -> Result<Self, String> {
		let path = std::env::temp_dir().join(format!("serein-gamestream-{}", random_hex()?));
		DirBuilder::new()
			.mode(0o700)
			.create(&path)
			.map_err(|_| "Could not create private streaming state")?;
		Ok(Self(path))
	}
	fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
		let path = self.0.join(name);
		let mut file = OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(&path)
			.map_err(|_| "Could not create private streaming file")?;
		file.write_all(bytes)
			.map_err(|_| "Could not write private streaming file")?;
		Ok(path)
	}
}
impl Drop for PrivateDirectory {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}
/// Own the child before its files, so cancellation kills it before removing private state.
struct Process {
	child: Child,
	_directory: PrivateDirectory,
}
