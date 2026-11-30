use super::{PrivateDirectory, Process, command, protocol::*, runtime_file};
use crate::{
	RemoteFrame, VideoSink,
	p2p_stream::{self, P2pAudioPlayer, P2pTarget, P2pWatchState, P2pWatchStats},
};
use quinn::{ConnectionError, Endpoint};
use serde_json::Value;
use std::{
	net::{Ipv4Addr, SocketAddr},
	process::Stdio,
	sync::{Arc, atomic::AtomicU16, mpsc},
	time::{Duration, Instant},
};
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
	sync::watch,
};

struct EndpointOwner(Endpoint);
impl Drop for EndpointOwner {
	fn drop(&mut self) {
		self.0.close(0u32.into(), b"Stopped watching");
	}
}
fn integer(meta: &Value, key: &str, min: u64, max: u64) -> Result<u32, String> {
	meta.get(key)
		.and_then(Value::as_u64)
		.filter(|v| (min..=max).contains(v))
		.map(|v| v as u32)
		.ok_or_else(|| format!("Invalid Sunshine session field: {key}"))
}
async fn record<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(u8, Vec<u8>), String> {
	let tag = reader
		.read_u8()
		.await
		.map_err(|_| "The Moonlight media process ended")?;
	let max = match tag {
		b'V' => MAX_PICTURE,
		b'A' => MAX_AUDIO,
		b'P' => 16,
		b'R' => 0,
		b'T' => 8,
		b'E' => 1024,
		_ => return Err("Unknown Moonlight IPC message".into()),
	};
	Ok((tag, read_blob(reader, max).await?))
}
/// The FFmpeg-decoded planes are delivered straight to Serein's existing video sink.
/// There is no external player window and no recompression before the panel.
pub async fn run_viewer(
	target: P2pTarget,
	sink: VideoSink,
	volume: Arc<AtomicU16>,
	output_device: Option<String>,
	stats: watch::Sender<P2pWatchStats>,
	wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
	let helper = runtime_file("moonlight/launch")?;
	let directory = PrivateDirectory::new()?;
	stats.send_modify(|s| {
		s.state = P2pWatchState::Connecting;
		s.status = "Connecting to Sunshine session…".into();
	});
	(wake)();
	let addr = tokio::time::timeout(
		Duration::from_secs(5),
		tokio::net::lookup_host((target.host.as_str(), target.port)),
	)
	.await
	.map_err(|_| "Timed out resolving the streaming host")?
	.map_err(|_| "Could not resolve the streaming host")?
	.find(SocketAddr::is_ipv4)
	.ok_or("No IPv4 streaming address")?;
	let mut endpoint = Endpoint::client(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
		.map_err(|_| "Could not open the invitation connection")?;
	endpoint.set_default_client_config(p2p_stream::build_client_config(target.fingerprint)?);
	let endpoint = EndpointOwner(endpoint);
	let conn = tokio::time::timeout(
		Duration::from_secs(10),
		endpoint
			.0
			.connect(addr, "serein-p2p")
			.map_err(|_| "Could not connect to streaming host")?,
	)
	.await
	.map_err(|_| "Streaming connection timed out; check Tailscale and the firewall")?
	.map_err(|_| "Streaming host certificate or handshake rejected")?;
	let (mut send, mut recv) = conn
		.open_bi()
		.await
		.map_err(|_| "Could not open the streaming control channel")?;
	let mut auth = Vec::from(&MAGIC[..]);
	auth.extend_from_slice(&target.token);
	send.write_all(&auth)
		.await
		.map_err(|_| "Streaming authentication failed")?;
	let meta = tokio::time::timeout(Duration::from_secs(5), read_blob(&mut recv, MAX_CONTROL))
		.await
		.map_err(|_| "Streaming authentication timed out")??;
	let meta: Value =
		serde_json::from_slice(&meta).map_err(|_| "Invalid Sunshine session metadata")?;
	let port = integer(&meta, "port", 1029, 65514)?;
	let width = integer(&meta, "width", 2, 3840)?;
	let height = integer(&meta, "height", 2, 2160)?;
	let fps = integer(&meta, "fps", 15, 165)?;
	let bitrate = integer(&meta, "bitrate", 250, 150000)?;
	let cert = meta
		.get("certificate")
		.and_then(Value::as_str)
		.filter(|s| s.len() <= 8192 && s.starts_with("-----BEGIN CERTIFICATE-----"))
		.ok_or("Missing Sunshine identity")?;
	let cert = directory.write("server.pem", cert.as_bytes())?;
	let mut random = [0; 2];
	getrandom::fill(&mut random).map_err(|_| "System randomness unavailable")?;
	let pin = format!("{:04}", u16::from_be_bytes(random) % 10000);
	let mut child = command(&helper)
		.arg(addr.ip().to_string())
		.arg(port.to_string())
		.arg(&directory.0)
		.args([
			width.to_string(),
			height.to_string(),
			fps.to_string(),
			bitrate.to_string(),
		])
		.arg(cert)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.map_err(|_| "Could not start the bundled Moonlight receiver")?;
	let mut input = child
		.stdin
		.take()
		.ok_or("Missing Moonlight input channel")?;
	input
		.write_all(format!("{pin}\n").as_bytes())
		.await
		.map_err(|_| "Moonlight startup failed")?;
	let mut output = child
		.stdout
		.take()
		.ok_or("Missing Moonlight picture channel")?;
	let _process = Process {
		child,
		_directory: directory,
	};
	let has_audio = meta.get("audio").and_then(Value::as_bool).unwrap_or(false);
	let (audio_tx, audio_rx) = mpsc::sync_channel::<Vec<f32>>(8);
	let audio_stats = stats.clone();
	let audio_worker = std::thread::Builder::new()
		.name("moonlight-audio".into())
		.spawn(move || {
			// An independent stereo output retains the native Moonlight audio quality even
			// while Serein's mono participant-call mixer is active. The OS mixes the outputs.
			let mut player = if has_audio {
				P2pAudioPlayer::open(output_device.as_deref(), volume).ok()
			} else {
				None
			};
			while let Ok(samples) = audio_rx.recv() {
				if let Some(player) = &mut player {
					player.push_interleaved(&samples);
					audio_stats.send_if_modified(|s| {
						if !s.audio_active {
							s.audio_active = true;
							true
						} else {
							false
						}
					});
				}
			}
		})
		.map_err(|_| "Could not start the Moonlight stereo playback worker")?;
	// The bounded sender closes when this future is cancelled; the audio worker then exits.
	let _audio_worker = audio_worker;
	stats.send_modify(|s| {
		s.state = P2pWatchState::Authenticating;
		s.width = width;
		s.height = height;
		s.status = "Pairing with the private Sunshine host…".into();
	});
	(wake)();
	let mut approved = false;
	let mut paired = false;
	let mut seen = 0u32;
	let mut since = Instant::now();
	// Audio and metrics can outlive a failed video path. Only a valid picture
	// renews the video deadline; arbitrary IPC activity cannot keep loading alive.
	let mut video_deadline = tokio::time::Instant::now() + Duration::from_secs(35);
	loop {
		let (tag, bytes) = tokio::select! {
			biased;
			_ = tokio::time::sleep_until(video_deadline) => return Err(match stats.borrow().state {
				P2pWatchState::Authenticating => "Moonlight did not finish pairing with Sunshine",
				P2pWatchState::Watching => "Moonlight stopped receiving video; try reopening the stream",
				_ => "Sunshine is connected but no video arrived; check host capture and the Tailscale or LAN connection",
			}.into()),
			reason = conn.closed() => match reason {
				ConnectionError::ApplicationClosed(close)
					if close.error_code.into_inner() == 0 && close.reason.as_ref() == b"Screen sharing ended" => return Ok(()),
				_ => return Err("The connection to the Sunshine host closed; try reopening the stream".into()),
			},
			record = record(&mut output) => record?,
		};
		match tag {
			b'P' if !approved => {
				if bytes.len() != 16 || !bytes.iter().all(u8::is_ascii_hexdigit) {
					return Err("Invalid Moonlight pairing identity".into());
				}
				let mut approval = Vec::from(pin.as_bytes());
				approval.extend_from_slice(&bytes);
				write_blob(&mut send, &approval).await?;
				let reply = tokio::time::timeout(
					Duration::from_secs(25),
					read_blob(&mut recv, MAX_CONTROL),
				)
				.await
				.map_err(|_| "Sunshine pairing approval timed out")?
				.map_err(
					|_| "The Sunshine host could not approve this pairing; try joining again",
				)?;
				if reply != b"approved" {
					return Err("Sunshine pairing was rejected".into());
				}
				approved = true;
			}
			b'R' if approved && !paired => {
				write_blob(&mut send, b"ready").await?;
				let reply = tokio::time::timeout(
					Duration::from_secs(10),
					read_blob(&mut recv, MAX_CONTROL),
				)
				.await
				.map_err(|_| "Sunshine pairing completion timed out")??;
				if reply != b"ready" {
					return Err("Sunshine pairing did not complete".into());
				}
				paired = true;
				video_deadline = tokio::time::Instant::now() + Duration::from_secs(35);
				stats.send_modify(|s| {
					s.state = P2pWatchState::WaitingVideo;
					s.status = "Sunshine connected · waiting for captured video…".into();
				});
				(wake)();
			}
			b'V' if paired => {
				let (picture, hardware) = picture(&bytes)?;
				video_deadline = tokio::time::Instant::now() + Duration::from_secs(35);
				seen = seen.saturating_add(1);
				let first = stats.borrow().state != P2pWatchState::Watching;
				if first || since.elapsed() >= Duration::from_secs(1) {
					stats.send_modify(|s| {
						s.state = P2pWatchState::Watching;
						s.status = "Watching Sunshine/Moonlight in Serein".into();
						s.width = picture.width;
						s.height = picture.height;
						s.hardware_decode = hardware;
						if !first {
							s.fps =
								(f64::from(seen) / since.elapsed().as_secs_f64()).round() as u32;
						}
						// Media rate and RTT arrive from the actual Moonlight receiver's T records.
					});
					seen = 0;
					since = Instant::now();
					(wake)();
				}
				sink(RemoteFrame {
					user: 0,
					presentation: None,
					picture,
				});
			}
			b'T' => {
				if bytes.len() != 8 {
					return Err("Invalid Moonlight statistics message".into());
				}
				stats.send_modify(|s| {
					s.bitrate_kbps = u32::from_be_bytes(bytes[..4].try_into().unwrap());
					s.rtt_ms = u32::from_be_bytes(bytes[4..].try_into().unwrap());
				});
				(wake)();
			}
			b'A' if has_audio => {
				if bytes.len() % 8 != 0 {
					return Err("Invalid Moonlight stereo sample block".into());
				}
				let samples = bytes
					.as_chunks::<4>()
					.0
					.iter()
					.map(|p| f32::from_le_bytes(*p))
					.map(|v| {
						if v.is_finite() {
							v.clamp(-1.0, 1.0)
						} else {
							0.0
						}
					})
					.collect();
				let _ = audio_tx.try_send(samples);
			}
			b'A' => {}
			b'E' => {
				return Err(String::from_utf8(bytes)
					.unwrap_or_else(|_| "Moonlight media startup failed".into()));
			}
			_ => return Err("Unexpected Moonlight session message".into()),
		}
	}
}
