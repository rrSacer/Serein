use super::{PrivateDirectory, Process, command, protocol::*, random_hex, runtime_file};
use crate::{
	VideoSink,
	p2p_stream::{self, P2pHostState, P2pHostStats, P2pTarget},
};
use client_core::screen::{Settings, SourceId};
use futures_util::StreamExt;
use quinn::{Connection, Endpoint};
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use std::{
	net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket},
	process::Stdio,
	sync::{Arc, atomic::AtomicU16},
	time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
	sync::{Mutex, Semaphore, watch},
	task::JoinSet,
};
use zeroize::Zeroizing;

struct Admin {
	client: wreq::Client,
	base: String,
	password: Zeroizing<String>,
}
impl Admin {
	async fn request(&self, path: &str, body: Option<Value>) -> Result<Value, String> {
		let request = if let Some(body) = body {
			self.client.post(format!("{}{path}", self.base)).json(&body)
		} else {
			self.client.get(format!("{}{path}", self.base))
		};
		let response = request
			.basic_auth("serein", Some(self.password.as_str()))
			.send()
			.await
			.map_err(|_| "Could not reach the private Sunshine instance")?;
		if !response.status().is_success() {
			return Err("Private Sunshine API rejected the request".into());
		}
		let mut bytes = Vec::new();
		let mut stream = response.bytes_stream();
		while let Some(chunk) = stream.next().await {
			let chunk = chunk.map_err(|_| "Sunshine response ended early")?;
			if bytes.len() + chunk.len() > 64 * 1024 {
				return Err("Sunshine response exceeded its limit".into());
			}
			bytes.extend_from_slice(&chunk);
		}
		serde_json::from_slice(&bytes).map_err(|_| "Invalid Sunshine control response".into())
	}
	async fn pair(
		&self,
		ip: std::net::IpAddr,
		pin: &str,
		name: &str,
		submitted: &mut bool,
	) -> Result<(), String> {
		for _ in 0..80 {
			let response = self.request("/api/pin", None).await?;
			let candidates: Vec<_> = response
				.get("pairings")
				.and_then(Value::as_array)
				.into_iter()
				.flatten()
				.filter(|p| {
					p.get("address")
						.and_then(Value::as_str)
						.and_then(|v| v.parse::<std::net::IpAddr>().ok())
						== Some(ip) && p.get("name").and_then(Value::as_str) == Some(name)
				})
				.collect();
			if candidates.len() > 1 {
				return Err(
					"More than one Sunshine pairing from this address; retry joining".into(),
				);
			}
			if let Some(candidate) = candidates.first() {
				let id = candidate
					.get("id")
					.and_then(Value::as_str)
					.ok_or("Missing Sunshine pairing identifier")?;
				if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
					return Err("Invalid Sunshine pairing identifier".into());
				}
				*submitted = true;
				let result = self
					.request(
						"/api/pin",
						Some(json!({"pairing_id": id, "pin": pin, "name": name})),
					)
					.await?;
				return if result.get("status").and_then(Value::as_bool) == Some(true) {
					Ok(())
				} else {
					// Sunshine returns false when the cryptographic pairing failed or was cancelled.
					if result.get("status").and_then(Value::as_bool) == Some(false) {
						*submitted = false;
					}
					Err("Sunshine did not approve the viewer".into())
				};
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		Err("Sunshine pairing request did not arrive".into())
	}
	async fn revoke(&self, name: &str) -> Result<(), String> {
		let clients = self.request("/api/clients/list", None).await?;
		let clients = clients
			.get("named_certs")
			.and_then(Value::as_array)
			.ok_or("Invalid Sunshine client list")?;
		if clients.len() > p2p_stream::MAX_VIEWERS + 1 {
			return Err("Sunshine client identity limit exceeded".into());
		}
		let matching: Vec<_> = clients
			.iter()
			.filter(|c| c.get("name").and_then(Value::as_str) == Some(name))
			.collect();
		if matching.len() != 1 {
			return Err("Could not prove that the pending Sunshine identity was revoked".into());
		}
		for client in matching {
			let id = client
				.get("uuid")
				.and_then(Value::as_str)
				.ok_or("Missing Sunshine client identity")?;
			let disabled = self
				.request(
					"/api/clients/update",
					Some(json!({"uuid":id,"enabled":false})),
				)
				.await?;
			if disabled.get("status").and_then(Value::as_bool) != Some(true) {
				return Err("Could not disable the Sunshine viewer".into());
			}
			let removed = self
				.request("/api/clients/unpair", Some(json!({"uuid":id})))
				.await?;
			if removed.get("status").and_then(Value::as_bool) != Some(true) {
				return Err("Could not remove the Sunshine viewer identity".into());
			}
		}
		Ok(())
	}
}
fn choose_ports() -> Result<u16, String> {
	for _ in 0..64 {
		let mut random = [0; 2];
		getrandom::fill(&mut random).map_err(|_| "System randomness unavailable")?;
		let port = 32000 + u16::from_be_bytes(random) % 28000;
		let tcp: Result<Vec<_>, _> = [-5i32, 0, 1, 21]
			.into_iter()
			.map(|offset| {
				TcpListener::bind((Ipv4Addr::UNSPECIFIED, (i32::from(port) + offset) as u16))
			})
			.collect();
		let udp: Result<Vec<_>, _> = [9, 10, 11]
			.into_iter()
			.map(|offset| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port + offset)))
			.collect();
		if tcp.is_ok() && udp.is_ok() {
			return Ok(port);
		}
	}
	Err("No free Sunshine streaming port range".into())
}
async fn start_sunshine(
	settings: Settings,
	audio_sink: Option<&str>,
) -> Result<(Process, Admin, u16, String), String> {
	let sunshine = runtime_file("sunshine/AppRun")?;
	let helper = runtime_file("moonlight/launch")?;
	let directory = PrivateDirectory::new()?;
	let diagnostics =
		cfg!(debug_assertions) && std::env::var("SEREIN_SYNTHETIC_CAPTURE").as_deref() == Ok("1");
	let mut certificate = command(&helper);
	if diagnostics {
		certificate.stderr(Stdio::inherit());
	}
	let mut certificate = certificate
		.arg("--make-certificate")
		.arg(&directory.0)
		.spawn()
		.map_err(|_| "Could not create Sunshine identity")?;
	let status = tokio::time::timeout(Duration::from_secs(10), certificate.wait())
		.await
		.map_err(|_| "Sunshine identity creation timed out")?
		.map_err(|_| "Sunshine identity helper stopped")?;
	if !status.success() {
		return Err("Could not create Sunshine identity".into());
	}
	let cert = std::fs::read_to_string(directory.0.join("client.pem"))
		.map_err(|_| "Missing Sunshine certificate")?;
	if cert.len() > 8192 {
		return Err("Sunshine certificate exceeds its limit".into());
	}
	let base = choose_ports()?;
	let password = Zeroizing::new(random_hex()?);
	let salt = random_hex()?;
	let hash = digest(&SHA256, format!("{}{salt}", password.as_str()).as_bytes());
	// Sunshine util::hex serializes the SHA-256 array in reverse byte order, uppercase.
	let hash: String = hash
		.as_ref()
		.iter()
		.rev()
		.map(|v| format!("{v:02X}"))
		.collect();
	let credentials = directory.write(
		"credentials.json",
		&serde_json::to_vec(&json!({"username":"serein","password":hash,"salt":salt})).unwrap(),
	)?;
	let apps = directory.write(
		"apps.json",
		br#"{"apps":[{"name":"Serein Desktop","image-path":""}],"env":{}}"#,
	)?;
	let capture = match settings.source {
		SourceId::Portal => "portal", SourceId::X11Desktop => "x11",
		_ => return Err("This Sunshine backend currently captures through the Linux system picker or X11 desktop".into()),
	};
	let log_level = if diagnostics { 2 } else { 4 };
	let audio_config = audio_sink.map_or_else(String::new, |sink| format!("audio_sink = {sink}\n"));
	let config = format!(
		"sunshine_name = Serein\nport = {base}\nbind_address = 0.0.0.0\naddress_family = ipv4\norigin_web_ui_allowed = pc\nupnp = disabled\nsystem_tray = disabled\nmin_log_level = {log_level}\nlog_path = /dev/null\ncapture = {capture}\nkeyboard = disabled\nmouse = disabled\ncontroller = disabled\nstream_audio = {}\n{audio_config}fec_percentage = 20\ncredentials_file = {}\nfile_state = {}\nfile_apps = {}\npkey = {}\ncert = {}\n",
		if audio_sink.is_some() {
			"enabled"
		} else {
			"disabled"
		},
		credentials.display(),
		directory.0.join("state.json").display(),
		apps.display(),
		directory.0.join("key.pem").display(),
		directory.0.join("client.pem").display()
	);
	let config = directory.write("sunshine.conf", config.as_bytes())?;
	let mut sunshine = command(&sunshine);
	if diagnostics {
		sunshine.stdout(Stdio::inherit()).stderr(Stdio::inherit());
	}
	if let Some(sink) = audio_sink {
		// Even the upstream fallback for a missing monitor must never select a microphone
		// or the system mix. Pulse fails to open this explicit source if the sink disappears.
		sunshine.env("PULSE_SOURCE", format!("{sink}.monitor"));
	}
	let child = sunshine
		.arg(config)
		.env("CONFIGURATION_DIRECTORY", &directory.0)
		.spawn()
		.map_err(|_| "Could not start the bundled Sunshine host")?;
	let mut process = Process {
		child,
		_directory: directory,
	};
	let store = wreq::tls::trust::CertStore::from_pem_stack(cert.as_bytes())
		.map_err(|_| "Invalid private Sunshine certificate")?;
	let client = wreq::Client::builder()
		.no_proxy()
		.redirect(wreq::redirect::Policy::none())
		.tls_cert_store(store)
		.tls_verify_hostname(false)
		.timeout(Duration::from_secs(15))
		.connect_timeout(Duration::from_secs(1))
		.build()
		.map_err(|_| "Could not create Sunshine control client")?;
	let admin = Admin {
		client,
		base: format!("https://127.0.0.1:{}", base + 1),
		password,
	};
	let portal = matches!(settings.source, SourceId::Portal);
	let timeout = Duration::from_secs(if portal { 120 } else { 25 });
	let deadline = tokio::time::Instant::now() + timeout;
	loop {
		if let Some(status) = process
			.child
			.try_wait()
			.map_err(|_| "Could not inspect Sunshine process")?
		{
			return Err(match status.code() {
				Some(126 | 127) => {
					"Could not run the Sunshine host; check the installation and its Linux libraries"
				}
				_ => {
					"Sunshine stopped during startup; check screen capture permissions and graphics drivers"
				}
			}
			.into());
		}
		match tokio::time::timeout_at(deadline, admin.request("/api/pin", None)).await {
			Ok(Ok(_)) => return Ok((process, admin, base, cert)),
			Ok(Err(error)) if error == "Private Sunshine API rejected the request" => {
				return Err("Sunshine started but rejected its local control credentials".into());
			}
			_ if tokio::time::Instant::now() >= deadline => break,
			_ => tokio::time::sleep(Duration::from_millis(200)).await,
		}
	}
	Err(if portal {
		"Sunshine did not start; confirm the monitor in the system picker and check that PipeWire and your desktop's screen-sharing portal are running"
	} else {
		"Sunshine did not start its private control API; check that an X11 display and encoder are available"
	}.into())
}
struct EndpointOwner(Endpoint);
impl Drop for EndpointOwner {
	fn drop(&mut self) {
		self.0.close(0u32.into(), b"Screen sharing ended");
	}
}
struct ViewerLease {
	active: bool,
	stats: watch::Sender<P2pHostStats>,
	wake: Arc<dyn Fn() + Send + Sync>,
}
impl Drop for ViewerLease {
	fn drop(&mut self) {
		if !self.active {
			return;
		}
		self.stats
			.send_modify(|s| s.viewers = s.viewers.saturating_sub(1));
		(self.wake)();
	}
}
async fn serve(
	conn: Connection,
	token: [u8; 16],
	meta: Arc<Vec<u8>>,
	admin: Arc<Mutex<Admin>>,
	viewer: Option<ViewerLease>,
	fault: watch::Sender<Option<String>>,
) -> Result<(), String> {
	let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(5), conn.accept_bi())
		.await
		.map_err(|_| "Viewer handshake timed out")?
		.map_err(|_| "Viewer handshake closed")?;
	let mut auth = [0; 21];
	tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut auth))
		.await
		.map_err(|_| "Viewer authentication timed out")?
		.map_err(|_| "Viewer authentication closed")?;
	if &auth[..5] != MAGIC || !bool::from(auth[5..].ct_eq(&token)) {
		conn.close(1u32.into(), b"Invalid invitation");
		return Err("Invalid streaming invitation".into());
	}
	write_blob(&mut send, &meta).await?;
	let _lease = viewer.map(|mut lease| {
		lease.active = true;
		lease.stats.send_modify(|s| s.viewers += 1);
		(lease.wake)();
		lease
	});
	// Only one PIN approval at a time; never approve a different source address.
	let approval = tokio::time::timeout(Duration::from_secs(20), read_blob(&mut recv, 20))
		.await
		.map_err(|_| "Viewer pairing timed out")??;
	if approval.len() != 20
		|| !approval[..4].iter().all(u8::is_ascii_digit)
		|| !approval[4..].iter().all(u8::is_ascii_hexdigit)
	{
		return Err("Invalid viewer pairing approval".into());
	}
	let pin = std::str::from_utf8(&approval[..4]).map_err(|_| "Invalid viewer pairing PIN")?;
	let name = format!(
		"Serein-{}",
		std::str::from_utf8(&approval[4..]).map_err(|_| "Invalid viewer identity")?
	);
	let mut submitted = false;
	let session = async {
		let admin = admin.lock().await;
		let pairing = tokio::time::timeout(
			Duration::from_secs(20),
			admin.pair(conn.remote_address().ip(), pin, &name, &mut submitted),
		)
		.await;
		drop(admin);
		pairing.map_err(|_| "Sunshine pairing timed out")??;
		write_blob(&mut send, b"approved").await?;
		let ready = tokio::time::timeout(Duration::from_secs(25), read_blob(&mut recv, 5))
			.await
			.map_err(|_| "Moonlight did not finish cryptographic pairing")??;
		if ready != b"ready" {
			return Err("Invalid Moonlight pairing completion".into());
		}
		write_blob(&mut send, b"ready").await?;
		let mut byte = [0];
		let _ = recv.read(&mut byte).await;
		Ok(())
	}
	.await;
	// A viewer whose PIN was never sent did not gain access. If sending the PIN may
	// have granted access, keep the fail-closed behavior when revocation is unproven.
	if submitted {
		let cleanup = tokio::time::timeout(Duration::from_secs(20), async {
			admin.lock().await.revoke(&name).await
		})
		.await;
		if !matches!(cleanup, Ok(Ok(()))) {
			fault.send_replace(Some(
				"Could not revoke a Sunshine viewer; sharing stopped".into(),
			));
		}
	}
	conn.close(0u32.into(), b"Viewer stopped");
	session
}
/// Start an isolated, view-only Sunshine host. Dropping the future kills only this process.
pub async fn run_host(
	settings: Settings,
	bitrate: u32,
	stats: watch::Sender<P2pHostStats>,
	wake: Arc<dyn Fn() + Send + Sync>,
	preview: Option<VideoSink>,
	audio_excluded: Vec<String>,
) -> Result<(), String> {
	if !settings.valid() {
		return Err("Invalid Sunshine screen settings".into());
	}
	stats.send_modify(|s| {
		s.status = if matches!(settings.source, SourceId::Portal) {
			"Starting Sunshine · confirm the monitor in the system picker if it opens"
		} else {
			"Starting Sunshine on the X11 desktop"
		}
		.into();
	});
	(wake)();
	let mut audio = if settings.audio {
		let sink = format!("serein_p2p_{}", random_hex()?);
		let bridge =
			crate::screen::audio_linux::FilteredAudio::start(sink.clone(), audio_excluded).await?;
		Some((sink, bridge))
	} else {
		None
	};
	let (mut process, admin, port, cert) =
		start_sunshine(settings, audio.as_ref().map(|(sink, _)| sink.as_str())).await?;
	let net = tokio::task::spawn_blocking(p2p_stream::discover_local_ips)
		.await
		.map_err(|_| "Could not discover the streaming address")?;
	let ip = net.best_ip();
	let (config, fingerprint) = p2p_stream::generate_ephemeral_server_config()?;
	let endpoint = EndpointOwner(
		Endpoint::server(config.clone(), SocketAddr::new(ip, 0))
			.map_err(|_| "Could not open the streaming invitation port")?,
	);
	let mut token = [0; 16];
	getrandom::fill(&mut token).map_err(|_| "System randomness unavailable")?;
	let control_port = endpoint
		.0
		.local_addr()
		.map_err(|_| "Missing streaming invitation port")?
		.port();
	let link = format!(
		"{}&engine=gamestream&w={}&h={}&fps={}",
		P2pTarget {
			host: ip.to_string(),
			port: control_port,
			token,
			fingerprint
		}
		.to_link(),
		settings.width,
		settings.height,
		settings.fps
	);
	let meta = Arc::new(serde_json::to_vec(&json!({"port":port,"width":settings.width,"height":settings.height,"fps":settings.fps,"bitrate":bitrate / 1000,"audio":audio.is_some(),"certificate":cert})).unwrap());
	let local_meta = Arc::new(serde_json::to_vec(&json!({"port":port,"width":640,"height":360,"fps":15,"bitrate":1000,"audio":false,"certificate":cert})).unwrap());
	let local = preview.as_ref().and_then(|_| {
		Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
			.ok()
			.map(EndpointOwner)
	});
	let admin = Arc::new(Mutex::new(admin));
	let slots = Arc::new(Semaphore::new(p2p_stream::MAX_VIEWERS));
	let mut tasks = JoinSet::new();
	let (fault_tx, mut fault_rx) = watch::channel(None);
	let mut local_token = token;
	if local.is_some() && getrandom::fill(&mut local_token).is_err() {
		return Err("System randomness unavailable".into());
	}
	let local_target = local.as_ref().and_then(|endpoint| {
		Some(P2pTarget {
			host: Ipv4Addr::LOCALHOST.to_string(),
			port: endpoint.0.local_addr().ok()?.port(),
			token: local_token,
			fingerprint,
		})
	});
	let preview_setup_failed = preview.is_some() && local_target.is_none();
	let local_viewer = async {
		if let Some((target, sink)) = local_target.zip(preview) {
			let (stats, _receiver) = watch::channel(Default::default());
			return super::viewer::run_viewer(
				target,
				sink,
				Arc::new(AtomicU16::new(0)),
				None,
				stats,
				Arc::new(|| {}),
			)
			.await;
		}
		std::future::pending().await
	};
	tokio::pin!(local_viewer);
	let mut preview_finished = false;
	let mut local_accepted = false;
	stats.send_replace(P2pHostStats {
		state: P2pHostState::Listening,
		link,
		ip: ip.to_string(),
		port: control_port,
		tailscale: matches!(ip, std::net::IpAddr::V4(ip) if p2p_stream::is_tailscale_ipv4(ip)),
		viewers: 0,
		fps: 0,
		bitrate_kbps: bitrate / 1000,
		status: "Sunshine ready".into(),
		local_preview_failed: preview_setup_failed,
	});
	(wake)();
	loop {
		tokio::select! {
			_ = async {
				match audio.as_mut() {
					Some((_, bridge)) => { let _ = (&mut bridge.ended).await; }
					None => std::future::pending().await,
				}
			} => {
				let _ = process.child.kill().await;
				return Err("Filtered audio stopped; restart sharing or turn off screen audio".into());
			}
			_ = fault_rx.changed() => { return Err(fault_rx.borrow().clone().unwrap_or_else(|| "Sunshine control stopped".into())); }
			status = process.child.wait() => { let _ = status; return Err("The Sunshine screen sharing process ended".into()); }
			incoming = endpoint.0.accept() => {
				let Some(incoming) = incoming else { return Ok(()); };
				let Ok(permit) = slots.clone().try_acquire_owned() else { incoming.refuse(); continue; };
				let meta = meta.clone(); let admin = admin.clone(); let stats = stats.clone(); let wake = wake.clone(); let fault = fault_tx.clone();
				tasks.spawn(async move {
					let _permit = permit;
					if let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(5), incoming).await {
						let owner = conn.clone(); let _ = serve(conn, token, meta, admin, Some(ViewerLease { active: false, stats, wake }), fault).await;
						owner.close(0u32.into(), b"Viewer session ended");
					}
				});
			}
			_ = &mut local_viewer, if !preview_finished => {
				preview_finished = true;
				stats.send_modify(|s| s.local_preview_failed = true);
				(wake)();
			}
			incoming = async {
				match &local {
					Some(endpoint) => endpoint.0.accept().await,
					None => std::future::pending().await,
				}
			}, if !local_accepted && !preview_finished => {
				let Some(incoming) = incoming else {
					local_accepted = true;
					continue;
				};
				let meta = local_meta.clone();
				let admin = admin.clone();
				let fault = fault_tx.clone();
				let local_endpoint = local.as_ref().unwrap().0.clone();
				// The preview has its own loopback endpoint and does not consume a remote slot.
				tasks.spawn(async move {
					if let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(5), incoming).await {
						let _ = serve(conn, local_token, meta, admin, None, fault).await;
					}
					local_endpoint.close(0u32.into(), b"Local preview ended");
				});
				local_accepted = true;
			}
			_ = tasks.join_next(), if !tasks.is_empty() => {}
		}
	}
}
