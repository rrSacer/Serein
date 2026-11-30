//! Explicit synthetic-only end-to-end workload for the native media engine.
//! Run under Xvfb with SEREIN_SYNTHETIC_CAPTURE=1 and the runtime beside this executable.
#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	use client_core::screen::{Settings, SourceId};
	use discord_voice::{
		gamestream,
		p2p_stream::{P2pHostStats, P2pTarget, P2pWatchStats},
	};
	use std::{
		sync::{
			Arc,
			atomic::{AtomicU16, AtomicU32, Ordering},
		},
		time::{Duration, Instant},
	};
	use tokio::sync::watch;
	if std::env::var("SEREIN_SYNTHETIC_CAPTURE").as_deref() != Ok("1") {
		return Err("This workload requires Xvfb and explicit SEREIN_SYNTHETIC_CAPTURE=1".into());
	}
	let mut pattern = tokio::process::Command::new("ffplay")
		.args([
			"-loglevel",
			"error",
			"-f",
			"lavfi",
			"-i",
			"testsrc2=size=1280x720:rate=60",
			"-an",
			"-autoexit",
		])
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.kill_on_drop(true)
		.spawn()?;
	let settings = Settings {
		source: SourceId::X11Desktop,
		width: 1280,
		height: 720,
		fps: 60,
		cursor: true,
		audio: true,
	};
	let preview_frames = Arc::new(AtomicU32::new(0));
	let count = preview_frames.clone();
	let preview: discord_voice::VideoSink = Arc::new(move |frame| {
		if frame.picture.width == 640 && frame.picture.height == 360 && frame.picture.is_valid() {
			count.fetch_add(1, Ordering::Relaxed);
		}
	});
	let (host_tx, mut host_stats) = watch::channel(P2pHostStats::default());
	let host = tokio::spawn(gamestream::run_host(
		settings,
		10_000_000,
		host_tx,
		Arc::new(|| {}),
		Some(preview),
		Vec::new(),
	));
	let link = match tokio::time::timeout(Duration::from_secs(50), async {
		loop {
			let link = host_stats.borrow().link.clone();
			if !link.is_empty() {
				return Ok::<_, String>(link);
			}
			host_stats
				.changed()
				.await
				.map_err(|_| "Sunshine host startup failed")?;
		}
	})
	.await?
	{
		Ok(link) => link,
		Err(closed) => {
			host.await??;
			return Err(closed.into());
		}
	};
	// Start the first remote viewer during local preview startup. Rejoin using the
	// same invitation after revocation to exercise Sunshine's resume path as well.
	for attempt in 1..=2 {
		let preview_start = preview_frames.load(Ordering::Relaxed);
		let frames = Arc::new(AtomicU32::new(0));
		let count = frames.clone();
		let sink: discord_voice::VideoSink = Arc::new(move |frame| {
			if frame.picture.width == 1280
				&& frame.picture.height == 720
				&& frame.picture.is_valid()
			{
				count.fetch_add(1, Ordering::Relaxed);
			}
		});
		let (stats_tx, stats) = watch::channel(P2pWatchStats::default());
		let mut viewer = tokio::spawn(gamestream::run_viewer(
			P2pTarget::parse(&link)?,
			sink,
			Arc::new(AtomicU16::new(0)),
			None,
			stats_tx,
			Arc::new(|| {}),
		));
		let started = Instant::now();
		tokio::select! {
			outcome = &mut viewer => {
				outcome??;
				return Err("Moonlight exited before receiving video".into());
			}
			result = tokio::time::timeout(Duration::from_secs(50), async {
				while frames.load(Ordering::Relaxed) < 60
					|| preview_frames.load(Ordering::Relaxed) < preview_start + 10
				{
					tokio::time::sleep(Duration::from_millis(100)).await;
				}
			}) => {
				if result.is_err() {
					if host.is_finished() {
						host.await??;
					}
					return Err("Expected both local preview and remote Moonlight video".into());
				}
			}
		}
		if host_stats.borrow().viewers != 1 {
			return Err("Local preview must not count as a remote viewer".into());
		}
		println!(
			"Moonlight attempt {attempt}: {} decoded 1280x720 frames in {:?}; hardware_decode={}; local preview frames={}",
			frames.load(Ordering::Relaxed),
			started.elapsed(),
			stats.borrow().hardware_decode,
			preview_frames.load(Ordering::Relaxed) - preview_start,
		);
		viewer.abort();
		let _ = viewer.await;
		tokio::time::timeout(Duration::from_secs(25), async {
			while host_stats.borrow().viewers != 0 {
				host_stats.changed().await?;
			}
			Ok::<_, watch::error::RecvError>(())
		})
		.await??;
	}
	host.abort();
	let _ = host.await;
	let _ = pattern.kill().await;
	Ok(())
}
#[cfg(not(target_os = "linux"))]
fn main() {
	eprintln!("The native GameStream workload currently targets Linux");
}
