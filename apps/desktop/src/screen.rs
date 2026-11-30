//! Desktop ownership for one explicitly requested screen share.
use client_core::{
	Command, Event, State,
	screen::{self, P2pBitrate, Settings, ShareTransport},
	voice,
};
use discord_voice::p2p_stream::{self, P2pHostConfig};
use discord_voice::{Identity, Status, p2p_stream::P2pHostStats, screen::Worker};
use eframe::egui;
use model::Id;
use std::{
	borrow::Cow,
	sync::{Arc, mpsc},
	time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::watch, task::JoinHandle};
use zeroize::Zeroizing;

const SIGNAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Names why a share ended, under the same opt-in variable as the voice reports. A share
/// that stops by itself otherwise leaves only the latest status, which the stop overwrites.
fn note(event: &str, reason: &str) {
	if std::env::var_os("SEREIN_VOICE_DIAGNOSTICS").is_some_and(|value| value == "1") {
		eprintln!("[Serein voice Screen] {event}={reason}");
	}
}

pub(super) struct Call<'a> {
	pub generation: u64,
	pub channel: Id,
	pub request: u64,
	pub user: Id,
	pub peer: Option<Id>,
	pub session: &'a str,
	pub identity: Arc<Identity>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Context {
	generation: u64,
	channel: Id,
	request: u64,
	stream_request: u64,
}
struct Pending {
	context: Context,
	settings: Settings,
	user: Id,
	peer: Option<Id>,
	session: Zeroizing<String>,
	identity: Arc<Identity>,
	rtc: Option<(Id, Id)>,
	server: Option<(voice::Secret, String)>,
	started: Instant,
}
#[derive(Clone)]
enum Notice {
	Status(&'static str),
	Failed(Cow<'static, str>),
}
#[cfg(target_os = "linux")]
#[derive(Default)]
struct LocalPreview {
	visible: std::sync::atomic::AtomicBool,
	frame: std::sync::Mutex<crate::watch::Slot>,
}
struct P2pOptions {
	bitrate: P2pBitrate,
	post_to_chat: bool,
	audio_excluded: Vec<String>,
}
struct P2pLive {
	#[cfg(target_os = "linux")]
	preview: Option<Arc<LocalPreview>>,
	stats: watch::Receiver<P2pHostStats>,
	post_to_chat: bool,
	auto_posted: bool,
	last_viewers: usize,
	posted_messages: Vec<(Id, Id)>,
}
struct Live {
	context: Context,
	worker: Option<Worker>,
	task: JoinHandle<()>,
	events: watch::Receiver<Option<Notice>>,
	p2p: Option<P2pLive>,
}
struct Closing {
	context: Context,
	started: Instant,
	timed_out: bool,
	/// The stop never reached Discord, as when signaling was down; it is sent again once the
	/// Gateway is back, since only Discord's stream deletion ends the LIVE state.
	unsent: bool,
}
struct SourceScan {
	generation: u64,
	context: Option<(u64, Id, u64)>,
	receive: mpsc::Receiver<Result<Vec<screen::Source>, &'static str>>,
}

#[cfg(target_os = "linux")]
type AudioScan = mpsc::Receiver<Result<Vec<(String, String)>, &'static str>>;

#[derive(Default)]
pub(super) struct Screen {
	preview_texture: crate::gpu_video::VideoTexture,
	pending: Option<Pending>,
	live: Option<Live>,
	closing: Option<Closing>,
	retiring: Option<mpsc::Receiver<Result<(), Cow<'static, str>>>>,
	source_scan: Option<SourceScan>,
	#[cfg(target_os = "linux")]
	audio_scan: Option<AudioScan>,
	command: Option<Command>,
	pending_invite_nonce: Option<(u64, String)>,
	cleanup_deletes: Vec<(u64, Id, Id)>,
	cleanup_links: Vec<String>,
	sequence: u64,
	/// Owned when it carries a run-time detail such as a Windows error code.
	status: Cow<'static, str>,
	/// Outcome to state once as a toast on the next poll; the stage keeps no status line.
	toast: Option<(ui::design::Level, Cow<'static, str>)>,
	/// Last viewer count Discord reported for the own stream, and a cue waiting for `poll`.
	viewers: Option<(Context, u16)>,
	viewer_cue: bool,
	share_cued: bool,
}
impl Screen {
	pub fn stop(&mut self) {
		self.pending = None;
		self.command = None;
		self.closing = None;
		self.viewers = None;
		self.viewer_cue = false;
		// Keep one in-flight OS enumeration tracked until it completes.
		self.retire_live();
		self.status = "Screen sharing stopped".into();
	}

	fn retire_live(&mut self) {
		self.preview_texture = Default::default();
		if let Some(live) = self.live.take() {
			live.task.abort();
			if let Some(p2p) = live.p2p {
				let link = p2p.stats.borrow().link.clone();
				if !link.is_empty() {
					self.cleanup_links.push(link);
				}
				for (channel, message) in p2p.posted_messages {
					self.cleanup_deletes
						.push((live.context.generation, channel, message));
				}
			}
			self.retiring = live.worker.map(Worker::shutdown);
		}
	}

	fn context(&self) -> Option<Context> {
		self.pending
			.as_ref()
			.map(|pending| pending.context)
			.or_else(|| self.live.as_ref().map(|live| live.context))
			.or_else(|| self.closing.as_ref().map(|closing| closing.context))
	}

	/// Stops sharing because something went wrong, and says so once.
	fn fail(&mut self, message: impl Into<Cow<'static, str>>) {
		let message = message.into();
		// The share dialog already shows this reason; the log keeps it for a report too. The
		// log takes fixed text only, so a reason built at run time is recorded by a label.
		let reason: &'static str = match &message {
			Cow::Borrowed(reason) => reason,
			Cow::Owned(_) => "Screen sharing stopped with a system error",
		};
		diagnostics::record_fields(
			diagnostics::Category::Voice,
			diagnostics::Level::Error,
			"share_failed",
			&[("reason", diagnostics::Value::Text(reason))],
		);
		self.toast = Some((ui::design::Level::Error, message.clone()));
		self.request_stop(message);
	}

	/// Starts closing the share, or only records the reason when no call owns it.
	fn request_stop(&mut self, message: impl Into<Cow<'static, str>>) {
		let message = message.into();
		note("share_stopped", &message);
		let Some(context) = self.context() else {
			self.status = message;
			return;
		};
		self.close(context, message);
	}

	/// Retires the live share, asks Discord to stop the stream (unless P2P), and shows `message`.
	fn close(&mut self, context: Context, message: impl Into<Cow<'static, str>>) {
		let is_p2p = self.live.as_ref().is_some_and(|live| live.p2p.is_some());
		self.pending = None;
		self.retire_live();
		if !is_p2p && self.closing.is_none() {
			self.closing = Some(Closing {
				context,
				started: Instant::now(),
				timed_out: false,
				unsent: false,
			});
			self.command = Some(Command::Voice(voice::Command::StopStream {
				channel: context.channel,
				request: context.request,
				stream_request: context.stream_request,
			}));
		}
		self.status = message.into();
	}

	/// Take matching stream secrets and track posted P2P invites before core reduction.
	pub fn observe(&mut self, state: &State, event: &mut Event) {
		if let Event::SendResult { nonce, result } = event
			&& let Some((expected_generation, expected_nonce)) = &self.pending_invite_nonce
			&& *expected_generation == state.generation
			&& expected_nonce == nonce
		{
			self.pending_invite_nonce = None;
			if let Ok(message) = result {
				if let Some(live) = &mut self.live
					&& live.context.generation == state.generation
					&& let Some(p2p) = &mut live.p2p
				{
					p2p.posted_messages.push((message.channel, message.id));
				} else {
					self.cleanup_deletes
						.push((state.generation, message.channel, message.id));
				}
			}
			return;
		}
		let Event::Voice(voice::Event::Stream {
			channel,
			request,
			stream_request,
			event,
		}) = event
		else {
			return;
		};
		let incoming = Context {
			generation: state.generation,
			channel: *channel,
			request: *request,
			stream_request: *stream_request,
		};
		if self.context() != Some(incoming) {
			return;
		}
		match event {
			screen::Event::Created {
				rtc_server,
				rtc_channel,
			} => {
				if let Some(pending) = &mut self.pending {
					pending.rtc = Some((*rtc_server, *rtc_channel));
				}
			}
			screen::Event::Server { token, endpoint } => {
				if self.live.is_some() {
					let _ = token.take();
					let _ = endpoint.take();
					self.fail("Discord changed the active screen-share server");
					return;
				}
				let Some(pending) = &mut self.pending else {
					return;
				};
				let Some(endpoint) = endpoint.take() else {
					let _ = token.take();
					self.fail("Discord screen-share server is unavailable");
					return;
				};
				let Some(token) = token.take() else {
					self.fail("Discord omitted the screen-share token");
					return;
				};
				pending.server = Some((token, endpoint));
			}
			screen::Event::Deleted { reason } => {
				self.pending = None;
				self.retire_live();
				self.closing = None;
				// A server-side end names its cause, so it is never mistaken for a local stop.
				self.status = reason.unwrap_or("Screen sharing stopped").into();
				if let Some(reason) = reason {
					self.toast = Some((ui::design::Level::Info, (*reason).into()));
				}
			}
			screen::Event::Failed(message) => match &mut self.closing {
				// Only the stop is in flight, so this is that stop being refused.
				Some(closing) if self.pending.is_none() && self.live.is_none() => {
					note("stop_unsent", message);
					closing.unsent = true;
				}
				_ => self.fail(*message),
			},
			screen::Event::Viewers(count) => {
				// As in Discord: chime when this stream gains a viewer while it had at most 25.
				let previous = self
					.viewers
					.filter(|(context, _)| *context == incoming)
					.map_or(0, |(_, count)| count);
				self.viewer_cue |= self.live.is_some() && *count > previous && previous <= 25;
				self.viewers = Some((incoming, *count));
			}
		}
	}

	pub fn poll(
		&mut self,
		runtime: &Runtime,
		state: &mut State,
		ui: &mut ui::MessagingUi,
		ctx: &egui::Context,
		call: Option<Call<'_>>,
	) -> Option<Command> {
		#[cfg(target_os = "linux")]
		{
			ui.screen.native_gamestream = discord_voice::gamestream::available();
		}
		if self
			.retiring
			.as_ref()
			.is_some_and(|done| !matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty)))
		{
			self.retiring = None;
		}
		if state.demo {
			if self.context().is_some() || self.live.is_some() {
				self.stop();
			}
			self.pending_invite_nonce = None;
			self.cleanup_deletes.clear();
			self.cleanup_links.clear();
			ui.screen.refresh_requested = false;
			ui.screen.request = None;
			ui.screen.busy = false;
			ui.screen.sharing = false;
			ui.screen.supported = false;
			ui.screen.preview = None;
			ui.screen.preview_paused = false;
			ui.screen.preview_status = None;
			ui.screen.capture_status = None;
			ui.screen.p2p_link = None;
			ui.screen.p2p_stats = None;
			ui.screen.p2p_post_chat_requested = false;
			return None;
		}
		ui.screen.supported = discord_voice::screen::supported();
		let cue = model::notification_preferences::Sound::ViewerJoin;
		if std::mem::take(&mut self.viewer_cue) && ui.notification_options.allows(cue) {
			ui.notification_preview = Some(cue);
			ctx.request_repaint();
		}
		if !ui.screen.open && ui.screen.request.is_none() && self.context().is_none() {
			ui.screen.sources.clear();
			ui.screen.selected = None;
		}

		if ui.screen.refresh_requested {
			ui.screen.refresh_requested = false;
			if !state.demo && self.source_scan.is_none() && ui.screen.supported {
				let (send, receive) = mpsc::sync_channel(1);
				let wake = ctx.clone();
				self.status = "Looking for screens and windows…".into();
				match std::thread::Builder::new()
					.name("screen-sources".into())
					.spawn(move || {
						let _ = send.send(discord_voice::screen::sources());
						wake.request_repaint();
					}) {
					Ok(_) => {
						self.source_scan = Some(SourceScan {
							generation: state.generation,
							context: ui.screen.context,
							receive,
						})
					}
					Err(_) => self.status = "Could not start screen source discovery".into(),
				}
			} else if !ui.screen.supported {
				self.status = "Screen sharing is unavailable on this platform".into();
			}
		}
		if let Some(scan) = &self.source_scan {
			match scan.receive.try_recv() {
				Ok(_)
					if !ui.screen.open
						|| scan.generation != state.generation
						|| scan.context != ui.screen.context =>
				{
					self.source_scan = None;
					if ui.screen.open {
						ui.screen.refresh_requested = true;
						ctx.request_repaint();
					}
				}
				Ok(Ok(sources)) => {
					ui.screen.sources = sources;
					ui.screen.selected = ui
						.screen
						.selected
						.filter(|selected| {
							ui.screen
								.sources
								.iter()
								.any(|source| source.id == *selected)
						})
						.or_else(|| ui.screen.sources.first().map(|source| source.id));
					self.status = if ui.screen.sources.is_empty() {
						"No shareable screens or windows were found".into()
					} else if cfg!(target_os = "linux") {
						"Choose the system picker or, on X11, explicitly share the entire desktop"
							.into()
					} else {
						"Choose a screen or window".into()
					};
					self.source_scan = None;
				}
				Ok(Err(error)) => {
					self.status = error.into();
					self.source_scan = None;
				}
				Err(mpsc::TryRecvError::Disconnected) => {
					self.status = "Screen source discovery stopped".into();
					self.source_scan = None;
				}
				Err(mpsc::TryRecvError::Empty) => {}
			}
		}

		#[cfg(target_os = "linux")]
		if ui.screen.open {
			if let Some(scan) = &self.audio_scan {
				match scan.try_recv() {
					Ok(apps) => {
						ui.screen.audio_apps = Some(apps);
						self.audio_scan = None;
					}
					Err(mpsc::TryRecvError::Disconnected) => {
						ui.screen.audio_apps = Some(Err("Audio application discovery stopped"));
						self.audio_scan = None;
					}
					Err(mpsc::TryRecvError::Empty) => {}
				}
			}
			if ui.screen.native_gamestream
				&& self.audio_scan.is_none()
				&& std::mem::take(&mut ui.screen.refresh_audio_apps)
			{
				let (send, receive) = mpsc::sync_channel(1);
				let wake = ctx.clone();
				ui.screen.audio_apps = None;
				let result = std::thread::Builder::new()
					.name("screen-audio-apps".into())
					.spawn(move || {
						let _ = send.send(discord_voice::screen::playback_apps());
						wake.request_repaint();
					});
				if result.is_ok() {
					self.audio_scan = Some(receive);
				} else {
					ui.screen.audio_apps = Some(Err("Could not start audio application discovery"));
				}
			}
		}

		let call_context = call
			.as_ref()
			.map(|call| (call.generation, call.channel, call.request));
		if let Some(current) = self.context()
			&& call_context != Some((current.generation, current.channel, current.request))
		{
			self.stop();
		}
		let is_p2p = self.live.as_ref().is_some_and(|live| live.p2p.is_some());
		if !is_p2p
			&& let Some(context) = self
				.pending
				.as_ref()
				.map(|pending| pending.context)
				.or_else(|| self.live.as_ref().map(|live| live.context))
			&& !state.has_stream_access(context.channel)
		{
			self.fail("Screen-share permission was removed; stopping sharing");
		}

		if let Some(request) = ui.screen.request.take() {
			match request {
				ui::screen::Request::Start {
					settings,
					transport,
					bitrate,
					post_to_chat,
					audio_excluded,
				} => {
					let requested = ui.screen.context;
					let valid = settings
						.valid()
						.then_some(())
						.and(call.as_ref())
						.filter(|call| {
							requested == Some((call.generation, call.channel, call.request))
								&& state.generation == call.generation
								&& (transport == ShareTransport::P2p
									|| state.can_stream(call.channel))
								&& state.voice.active.as_ref().is_some_and(|active| {
									active.channel == call.channel
										&& active.request == call.request
										&& matches!(
											active.phase,
											voice::Phase::Connected | voice::Phase::Waiting
										)
								})
						});
					if self.context().is_some() || self.retiring.is_some() {
						self.status = "Previous screen share is still closing".into();
						self.toast = Some((ui::design::Level::Warning, self.status.clone()));
					} else if let Some(call) = valid {
						self.sequence = self.sequence.wrapping_add(1).max(1);
						let context = Context {
							generation: call.generation,
							channel: call.channel,
							request: call.request,
							stream_request: self.sequence,
						};
						match transport {
							ShareTransport::Discord => {
								self.pending = Some(Pending {
									context,
									settings,
									user: call.user,
									peer: call.peer,
									session: Zeroizing::new(call.session.to_owned()),
									identity: call.identity.clone(),
									rtc: None,
									server: None,
									started: Instant::now(),
								});
								self.status = "Requesting screen-share connection…".into();
								self.command = Some(Command::Voice(voice::Command::StartStream {
									channel: context.channel,
									request: context.request,
									stream_request: context.stream_request,
								}));
							}
							ShareTransport::P2p => {
								if let Err(error) = self.start_p2p(
									runtime,
									context,
									settings,
									P2pOptions {
										bitrate,
										post_to_chat,
										audio_excluded,
									},
									ctx,
								) {
									self.status = error.into();
									self.toast =
										Some((ui::design::Level::Error, self.status.clone()));
								}
							}
						}
					} else {
						self.status = "Screen sharing requires the current connected call".into();
						self.toast = Some((ui::design::Level::Error, self.status.clone()));
					}
				}
				ui::screen::Request::Stop => {
					// Discord cues the end of this device's own share, like its start.
					let cue = model::notification_preferences::Sound::ScreenShareOff;
					if self.live.is_some() && ui.notification_options.allows(cue) {
						ui.notification_preview = Some(cue);
						ctx.request_repaint();
					}
					self.request_stop("Stopping screen sharing…")
				}
			}
		}

		if self
			.pending
			.as_ref()
			.is_some_and(|pending| pending.started.elapsed() >= SIGNAL_TIMEOUT)
		{
			self.fail("Discord did not provide screen-share connection details within 30 seconds");
		}
		if let Some(pending) = &self.pending {
			ctx.request_repaint_after(SIGNAL_TIMEOUT.saturating_sub(pending.started.elapsed()));
		}

		if self
			.pending
			.as_ref()
			.is_some_and(|pending| pending.rtc.is_some() && pending.server.is_some())
		{
			self.finish_start(runtime, ctx);
		}

		let mut failure: Option<Cow<'static, str>> = None;
		if let Some(live) = &mut self.live {
			match live.events.borrow_and_update().clone() {
				Some(Notice::Status(status)) => self.status = status.into(),
				Some(Notice::Failed(error)) => failure = Some(error),
				None => {}
			}
			if failure.is_none() {
				failure = live.worker.as_ref().and_then(Worker::result).map(|result| {
					result
						.err()
						.unwrap_or(Cow::Borrowed("Screen capture stopped"))
				});
			}
			if live.task.is_finished() && failure.is_none() {
				failure = Some("Screen-share connection ended".into());
			}
		}
		if let Some(error) = failure {
			self.fail(error);
		}
		let captured = self.live.as_ref().is_some_and(|live| {
			live.worker.as_ref().is_some_and(Worker::captured)
				|| live
					.p2p
					.as_ref()
					.is_some_and(|p2p| !p2p.stats.borrow().link.is_empty())
		});
		ui.screen.sharing = captured;
		// The worker is live while the Linux system picker is still open.
		if captured && !self.share_cued {
			self.share_cued = true;
			let cue = model::notification_preferences::Sound::ScreenShareOn;
			if ui.notification_options.allows(cue) {
				ui.notification_preview = Some(cue);
				ctx.request_repaint();
			}
		}
		if self.live.is_none() {
			self.share_cued = false;
		}
		if let Some(live) = &mut self.live {
			let on_channel = state.selected == Some(live.context.channel);
			let shown =
				on_channel && !ctx.input(|input| input.viewport().minimized.unwrap_or(false));
			ui.screen.preview_paused = captured && !shown;
			ui.screen.preview_status = None;
			if let Some(worker) = &live.worker {
				worker.set_preview_visible(shown);
				if let Some(frame) = worker.take_preview()
					&& shown
				{
					let picture = platform::video::Picture {
						width: frame.width(),
						height: frame.height(),
						layout: platform::video::Layout::Rgba,
						color: platform::video::Color::WEBRTC,
						rotation: 0,
						data: frame.as_raw().as_slice(),
					};
					ui.screen.preview = self.preview_texture.upload(ctx, "local-screen", picture);
				}
			}

			if let Some(p2p) = &mut live.p2p {
				let host_stats = p2p.stats.borrow().clone();
				#[cfg(target_os = "linux")]
				if let Some(preview) = &p2p.preview {
					use std::sync::atomic::Ordering;
					preview.visible.store(shown, Ordering::Relaxed);
					if shown && !host_stats.local_preview_failed {
						if let Ok(mut slot) = preview.frame.try_lock()
							&& let Some((picture, fresh)) = slot.as_mut()
							&& std::mem::take(fresh)
						{
							ui.screen.preview =
								self.preview_texture
									.upload(ctx, "local-screen", picture.borrow());
						}
					} else if host_stats.local_preview_failed {
						ui.screen.preview = None;
					}
					if captured && ui.screen.preview.is_none() {
						ui.screen.preview_status = Some(if host_stats.local_preview_failed {
							"screen-preview-unavailable"
						} else {
							"screen-preview-waiting"
						});
					}
				}
				if !host_stats.status.is_empty() {
					self.status = host_stats.status.clone().into();
				}
				if captured && host_stats.viewers > p2p.last_viewers && p2p.last_viewers <= 25 {
					self.viewer_cue = true;
				}
				p2p.last_viewers = host_stats.viewers;
				if captured && !host_stats.link.is_empty() {
					ui.screen.p2p_link = Some(host_stats.link.clone());
					ui.screen.p2p_stats = Some(screen::P2pShareStats {
						link: host_stats.link.clone(),
						ip: host_stats.ip.clone(),
						tailscale: host_stats.tailscale,
						viewers: u32::try_from(host_stats.viewers).unwrap_or(u32::MAX),
						fps: host_stats.fps,
						bitrate_kbps: host_stats.bitrate_kbps,
					});
					let manual_send = std::mem::take(&mut ui.screen.p2p_post_chat_requested);
					let want_auto = p2p.post_to_chat && !p2p.auto_posted;
					if (want_auto || manual_send)
						&& self.pending_invite_nonce.is_none()
						&& self.command.is_none()
					{
						if let Some(cmd) =
							state.prepare_send_to_channel(live.context.channel, &host_stats.link)
						{
							if let Command::Send { ref nonce, .. } = cmd {
								self.pending_invite_nonce =
									Some((live.context.generation, nonce.clone()));
							}
							p2p.auto_posted = true;
							self.command = Some(cmd);
						} else {
							p2p.auto_posted = true;
							if manual_send {
								self.toast = Some((
									ui::design::Level::Warning,
									"Could not send P2P invite to this chat".into(),
								));
							}
						}
					}
				} else {
					ui.screen.p2p_link = None;
					ui.screen.p2p_stats = None;
					ui.screen.p2p_post_chat_requested = false;
				}
			} else {
				ui.screen.p2p_link = None;
				ui.screen.p2p_stats = None;
				ui.screen.p2p_post_chat_requested = false;
			}
		} else {
			ui.screen.preview = None;
			ui.screen.preview_paused = false;
			ui.screen.preview_status = None;
			ui.screen.p2p_link = None;
			ui.screen.p2p_stats = None;
			ui.screen.p2p_post_chat_requested = false;
		}

		for link in self.cleanup_links.drain(..) {
			state.remove_p2p_stream_link(&link);
		}
		self.cleanup_deletes
			.retain(|(generation, _, _)| *generation == state.generation);
		if self.command.is_none()
			&& let Some((_, channel, message)) = self.cleanup_deletes.pop()
		{
			self.command = Some(Command::Delete { channel, message });
		}

		if let Some(closing) = &mut self.closing
			&& closing.unsent
			&& state.gateway_connected
			&& self.command.is_none()
		{
			closing.unsent = false;
			closing.started = Instant::now();
			closing.timed_out = false;
			self.command = Some(Command::Voice(voice::Command::StopStream {
				channel: closing.context.channel,
				request: closing.context.request,
				stream_request: closing.context.stream_request,
			}));
		}
		if let Some(closing) = &mut self.closing
			&& !closing.unsent
		{
			if !closing.timed_out && closing.started.elapsed() >= SIGNAL_TIMEOUT {
				closing.timed_out = true;
				self.status = "Discord did not acknowledge stopping screen share; leave the call before sharing again".into();
				self.toast = Some((ui::design::Level::Warning, self.status.clone()));
			}
			if !closing.timed_out {
				ctx.request_repaint_after(SIGNAL_TIMEOUT.saturating_sub(closing.started.elapsed()));
			}
		}
		ui.screen.busy = self.pending.is_some()
			|| self.live.is_some()
			|| self.closing.is_some()
			|| self.retiring.is_some();
		if let Some((level, message)) = self.toast.take() {
			ui.toasts.push(level, message);
		}
		ui.screen.status = self.status.clone();
		ui.screen.capture_status = self
			.live
			.as_ref()
			.and_then(|live| live.worker.as_ref().and_then(Worker::capture_status));
		self.command.take()
	}

	fn start_p2p(
		&mut self,
		runtime: &Runtime,
		context: Context,
		settings: Settings,
		options: P2pOptions,
		ctx: &egui::Context,
	) -> Result<(), &'static str> {
		let P2pOptions {
			bitrate,
			post_to_chat,
			audio_excluded,
		} = options;
		#[cfg(not(target_os = "linux"))]
		drop(audio_excluded);
		let target_bitrate = bitrate.bps(settings);
		#[cfg(target_os = "linux")]
		let native = discord_voice::gamestream::available();
		#[cfg(not(target_os = "linux"))]
		let native = false;
		let (worker, video) = if native {
			(None, None)
		} else {
			let wake = ctx.clone();
			let (worker, video) =
				Worker::start_p2p(settings, target_bitrate, move || wake.request_repaint())?;
			(Some(worker), Some(video))
		};
		let (send, events) = watch::channel(None);
		let (stats_tx, stats_rx) = watch::channel(P2pHostStats::default());
		let wake_task = ctx.clone();
		let wake_host = Arc::new({
			let wake = ctx.clone();
			move || wake.request_repaint()
		});
		#[cfg(target_os = "linux")]
		let preview = native.then(|| Arc::new(LocalPreview::default()));
		#[cfg(target_os = "linux")]
		let preview_sink: Option<discord_voice::VideoSink> = preview.clone().map(|preview| {
			let wake = ctx.clone();
			let sink: discord_voice::VideoSink = Arc::new(move |frame| {
				if preview.visible.load(std::sync::atomic::Ordering::Relaxed)
					&& let Ok(mut slot) = preview.frame.try_lock()
					&& crate::watch::store_frame(&mut slot, frame)
				{
					wake.request_repaint();
				}
			});
			sink
		});

		let task =
			runtime.spawn(async move {
				let result =
					if let Some(video) = video {
						let config = P2pHostConfig {
							initial_bitrate_bps: target_bitrate,
							..Default::default()
						};
						p2p_stream::run_p2p_host(video, config, stats_tx, wake_host).await
					} else {
						#[cfg(target_os = "linux")]
						{
							discord_voice::gamestream::run_host(
								settings,
								target_bitrate,
								stats_tx,
								wake_host,
								preview_sink,
								audio_excluded,
							)
							.await
						}
						#[cfg(not(target_os = "linux"))]
						{
							Err("The native Sunshine/Moonlight host is unavailable on this platform".to_owned())
						}
					};
				match result {
					Ok(()) => note("p2p_stream_transport_stopped", "ok"),
					Err(error) => {
						note("p2p_stream_transport_stopped", &error);
						send.send_replace(Some(Notice::Failed(error.into())));
					}
				}
				wake_task.request_repaint();
			});
		self.status = "Starting P2P screen share…".into();
		self.live = Some(Live {
			context,
			worker,
			task,
			events,
			p2p: Some(P2pLive {
				#[cfg(target_os = "linux")]
				preview,
				stats: stats_rx,
				post_to_chat,
				auto_posted: false,
				last_viewers: 0,
				posted_messages: Vec::new(),
			}),
		});
		Ok(())
	}

	fn finish_start(&mut self, runtime: &Runtime, ctx: &egui::Context) {
		let pending = self.pending.take().expect("complete screen negotiation");
		let context = pending.context;
		if let Err(error) = self.start(runtime, pending, ctx) {
			self.toast = Some((ui::design::Level::Error, error.into()));
			self.close(context, error);
		}
	}

	fn start(
		&mut self,
		runtime: &Runtime,
		mut pending: Pending,
		ctx: &egui::Context,
	) -> Result<(), &'static str> {
		let (rtc_server, rtc_channel) = pending.rtc.take().ok_or("Missing screen RTC identity")?;
		let (token, endpoint) = pending.server.take().ok_or("Missing screen server")?;
		let session = voice::Secret::new(pending.session.to_string())
			.map_err(|_| "Invalid screen voice session")?;
		let credentials = voice::VoiceConnection {
			channel: rtc_channel,
			guild: Some(rtc_server),
			user: pending.user,
			peer: pending.peer,
			session,
			token,
			endpoint,
			request: pending.context.stream_request,
		};
		let wake = ctx.clone();
		let (worker, video) = Worker::start(pending.settings, move || wake.request_repaint())?;
		let (send, events) = watch::channel(None);
		let wake = ctx.clone();
		let identity = pending.identity;
		let task = runtime.spawn(async move {
			let (status_send, status_wake) = (send.clone(), wake.clone());
			let result = discord_voice::run_stream(credentials, identity, video, move |event| {
				let status = match event {
					Status::Connecting => "Connecting screen-share transport…",
					Status::Discovering => "Checking screen-share network…",
					Status::TransportReady | Status::Securing => "Securing screen video…",
					Status::WaitingForPeer => "Screen preview · waiting for others",
					Status::Ready { .. } => "Sharing your screen",
					Status::RemoteAudio
					| Status::Speaking(_)
					| Status::CameraAvailable(_)
					| Status::Latency(_) => {
						return Ok(());
					}
				};
				status_send.send_replace(Some(Notice::Status(status)));
				status_wake.request_repaint();
				Ok(())
			})
			.await;
			match result {
				Ok(()) => note("stream_transport_stopped", "ok"),
				Err(error) => {
					note("stream_transport_stopped", error);
					send.send_replace(Some(Notice::Failed(error.into())));
				}
			}
			wake.request_repaint();
		});
		self.status = "Connecting screen-share transport…".into();
		self.live = Some(Live {
			context: pending.context,
			worker: Some(worker),
			task,
			events,
			p2p: None,
		});
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn waiting_dm_and_guild_calls_can_request_sharing_without_opening_capture() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		let ctx = egui::Context::default();
		for channel in [Id(22), Id(25)] {
			let mut state = test_support::demo_state();
			state.demo = false;
			let mut role = state.permissions.guilds[&Id(10)].roles.as_ref().unwrap()[0].clone();
			role.bits |= model::permissions::STREAM;
			state.apply(client_core::Envelope {
				generation: state.generation,
				event: Event::Permissions(client_core::permissions::Event::Role {
					guild: Id(10),
					role,
				}),
			});
			state.start_call(channel, false).unwrap();
			let active = state.voice.active.as_mut().unwrap();
			active.phase = voice::Phase::Waiting;
			let request = active.request;
			let mut ui = ui::MessagingUi::default();
			ui.screen.context = Some((state.generation, channel, request));
			ui.screen.request = Some(ui::screen::Request::Start {
				settings: Settings {
					source: screen::SourceId::Display(1),
					width: 1280,
					height: 720,
					fps: 30,
					cursor: true,
					audio: false,
				},
				transport: ShareTransport::Discord,
				bitrate: P2pBitrate::Auto,
				post_to_chat: false,
				audio_excluded: Vec::new(),
			});
			let call = Call {
				generation: state.generation,
				channel,
				request,
				user: Id(1),
				peer: (channel == Id(22)).then_some(Id(2)),
				session: "synthetic-session",
				identity: Identity::generate(),
			};
			let mut screen = Screen::default();
			assert!(matches!(
				screen.poll(&runtime, &mut state, &mut ui, &ctx, Some(call)),
				Some(Command::Voice(voice::Command::StartStream { .. }))
			));
			assert!(screen.pending.is_some());
			assert!(screen.live.is_none());

			// A routine Gateway reconnect must not read as a revoked share permission.
			for event in [Event::Disconnected, Event::Resumed] {
				state.apply(client_core::Envelope {
					generation: state.generation,
					event,
				});
				let call = Call {
					generation: state.generation,
					channel,
					request,
					user: Id(1),
					peer: (channel == Id(22)).then_some(Id(2)),
					session: "synthetic-session",
					identity: Identity::generate(),
				};
				assert!(
					screen
						.poll(&runtime, &mut state, &mut ui, &ctx, Some(call))
						.is_none()
				);
				assert!(screen.pending.is_some() && screen.closing.is_none());
			}
		}
	}

	fn pending(context: Context, settings: Settings) -> Pending {
		Pending {
			context,
			settings,
			user: Id(1),
			peer: None,
			session: Zeroizing::new("synthetic-session".into()),
			identity: Identity::generate(),
			rtc: Some((Id(30), Id(31))),
			server: Some((
				voice::Secret::new("synthetic-token".into()).unwrap(),
				"voice.discord.media:443".into(),
			)),
			started: Instant::now(),
		}
	}

	#[test]
	fn startup_failure_and_permission_revocation_request_stream_cleanup() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		let ctx = egui::Context::default();
		let context = Context {
			generation: State::default().generation,
			channel: Id(20),
			request: 7,
			stream_request: 8,
		};
		let mut screen = Screen {
			pending: Some(pending(
				context,
				Settings {
					source: screen::SourceId::Display(1),
					width: 1,
					height: 1,
					fps: 30,
					cursor: true,
					audio: false,
				},
			)),
			..Screen::default()
		};
		screen.finish_start(&runtime, &ctx);
		assert!(screen.pending.is_none() && screen.closing.is_some());
		assert!(matches!(
			screen.command.take(),
			Some(Command::Voice(voice::Command::StopStream {
				stream_request: 8,
				..
			}))
		));

		let mut state = State::default();
		state.voice.active = Some(voice::Call {
			channel: Id(20),
			guild: Some(Id(10)),
			connected_at: Some(Instant::now()),
			channel_started_at: None,
			server_muted: false,
			server_deafened: false,
			request: 7,
			phase: voice::Phase::Connected,
			muted: false,
			deafened: false,
			participants: vec![],
			error: None,
			reconnecting: None,
			camera: false,
			watching: None,
		});
		let mut screen = Screen {
			pending: Some(Pending {
				rtc: None,
				server: None,
				..pending(
					context,
					Settings {
						source: screen::SourceId::Display(1),
						width: 1280,
						height: 720,
						fps: 30,
						cursor: true,
						audio: false,
					},
				)
			}),
			..Screen::default()
		};
		let mut ui = ui::MessagingUi::default();
		let call = Call {
			generation: state.generation,
			channel: Id(20),
			request: 7,
			user: Id(1),
			peer: None,
			session: "synthetic-session",
			identity: Identity::generate(),
		};
		assert!(matches!(
			screen.poll(&runtime, &mut state, &mut ui, &ctx, Some(call)),
			Some(Command::Voice(voice::Command::StopStream {
				stream_request: 8,
				..
			}))
		));
		assert!(ui.screen.busy);
		assert!(ui.screen.status.contains("permission"));

		// Signaling refused that stop: it must go out again after reconnecting, or Discord keeps
		// the stream LIVE and the share button stays stuck.
		let call = |generation| Call {
			generation,
			channel: Id(20),
			request: 7,
			user: Id(1),
			peer: None,
			session: "synthetic-session",
			identity: Identity::generate(),
		};
		let mut refused = Event::Voice(voice::Event::Stream {
			channel: Id(20),
			request: 7,
			stream_request: 8,
			event: screen::Event::Failed(
				"Voice signaling is disconnected; screen-share action was not sent",
			),
		});
		screen.observe(&state, &mut refused);
		assert!(!state.gateway_connected);
		let generation = state.generation;
		assert!(
			screen
				.poll(&runtime, &mut state, &mut ui, &ctx, Some(call(generation)))
				.is_none()
		);
		assert!(ui.screen.busy);
		state.gateway_connected = true;
		let generation = state.generation;
		assert!(matches!(
			screen.poll(&runtime, &mut state, &mut ui, &ctx, Some(call(generation))),
			Some(Command::Voice(voice::Command::StopStream {
				stream_request: 8,
				..
			}))
		));
		let generation = state.generation;
		assert!(
			screen
				.poll(&runtime, &mut state, &mut ui, &ctx, Some(call(generation)))
				.is_none()
		);
	}

	#[test]
	fn p2p_share_skips_discord_signaling_and_deletes_posted_invite_on_stop() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		let ctx = egui::Context::default();
		let mut state = test_support::demo_state();
		state.demo = false;
		// Even without STREAM permission, P2P invite tracking and cleanup work natively.
		let context = Context {
			generation: state.generation,
			channel: Id(22),
			request: 3,
			stream_request: 1,
		};
		let (_tx, stats) = watch::channel(P2pHostStats::default());
		let (_ev_tx, events) = watch::channel(None);
		let settings = Settings {
			source: screen::SourceId::Display(1),
			width: 1280,
			height: 720,
			fps: 60,
			cursor: true,
			audio: false,
		};
		let Ok((worker, _video)) = Worker::start_p2p(settings, 8_000_000, || {}) else {
			// Headless CI environments without a capture backend can skip live capture construction.
			return;
		};
		let mut screen = Screen {
			live: Some(Live {
				context,
				worker: Some(worker),
				task: runtime.spawn(std::future::pending()),
				events,
				p2p: Some(P2pLive {
					#[cfg(target_os = "linux")]
					preview: None,
					stats,
					post_to_chat: true,
					auto_posted: true,
					last_viewers: 0,
					posted_messages: Vec::new(),
				}),
			}),
			pending_invite_nonce: Some((state.generation, "nonce-p2p".to_owned())),
			..Screen::default()
		};
		let mut msg = test_support::message(999, Id(22));
		msg.content = "serein-p2p://100.64.0.1:45123?t=0123456789abcdef0123456789abcdef&fp=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into();
		let mut send_event = Event::SendResult {
			nonce: "nonce-p2p".into(),
			result: Ok(msg.clone()),
		};
		screen.observe(&state, &mut send_event);
		assert!(screen.pending_invite_nonce.is_none());

		let mut ui = ui::MessagingUi::default();
		ui.screen.request = Some(ui::screen::Request::Stop);
		let cmd = screen.poll(&runtime, &mut state, &mut ui, &ctx, None);
		assert!(matches!(
			cmd,
			Some(Command::Delete {
				channel: Id(22),
				message: Id(999)
			})
		));
		assert!(screen.closing.is_none());
		let _ = msg.content.len();
	}
}
