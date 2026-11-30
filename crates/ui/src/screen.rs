//! Screen selection is a local intent; the desktop owns capture and stream credentials.
use client_core::{
	State,
	screen::{
		P2pBitrate, P2pShareStats, Resolution, Settings, ShareTransport, Source, SourceId,
		offered_frame_rates, offered_p2p_frame_rates, offered_resolutions, picture,
	},
	voice::Phase,
};
use model::Id;
use std::borrow::Cow;

pub enum Request {
	Start {
		settings: Settings,
		transport: ShareTransport,
		bitrate: P2pBitrate,
		post_to_chat: bool,
		audio_excluded: Vec<String>,
	},
	Stop,
}

/// The source and quality chosen when this device's share started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveShare {
	/// `None` when the platform picker exposes only a placeholder source name.
	pub title: Option<String>,
	pub height: u32,
	pub fps: u32,
	pub transport: ShareTransport,
}

pub struct ScreenUi {
	pub context: Option<(u64, Id, u64)>,
	pub open: bool,
	pub sources: Vec<Source>,
	pub selected: Option<SourceId>,
	pub refresh_requested: bool,
	pub request: Option<Request>,
	pub busy: bool,
	/// Capture has produced a frame for this device's live share.
	pub sharing: bool,
	/// Kept apart from the dialog so later picker changes do not relabel a running share.
	pub(crate) started: Option<LiveShare>,
	/// Owned when it carries a run-time detail such as a Windows error code.
	pub status: Cow<'static, str>,
	pub capture_status: Option<&'static str>,
	pub supported: bool,
	pub preview: Option<egui::load::SizedTexture>,
	pub preview_status: Option<&'static str>,
	/// The share is running and the local picture is intentionally not updating.
	pub preview_paused: bool,
	pub transport: ShareTransport,
	pub native_gamestream: bool,
	pub audio_apps: Option<Result<Vec<(String, String)>, &'static str>>,
	pub refresh_audio_apps: bool,
	audio_excluded: std::collections::BTreeMap<String, String>,
	pub bitrate: P2pBitrate,
	pub post_to_chat: bool,
	/// Active direct screen-sharing invitation (native GameStream or legacy QUIC).
	pub p2p_link: Option<String>,
	pub p2p_stats: Option<P2pShareStats>,
	pub p2p_post_chat_requested: bool,
	resolution: Resolution,
	/// Selection the current resolution was chosen for. `None` until sources arrive.
	quality_for: Option<SourceId>,
	fps: u32,
	cursor: bool,
	audio: bool,
}
impl Default for ScreenUi {
	fn default() -> Self {
		Self {
			context: None,
			open: false,
			sources: Vec::new(),
			selected: None,
			refresh_requested: false,
			request: None,
			busy: false,
			sharing: false,
			started: None,
			status: Cow::Borrowed(""),
			capture_status: None,
			supported: false,
			preview: None,
			preview_status: None,
			preview_paused: false,
			transport: ShareTransport::P2p,
			native_gamestream: false,
			audio_apps: None,
			refresh_audio_apps: false,
			audio_excluded: Default::default(),
			bitrate: P2pBitrate::Auto,
			post_to_chat: true,
			p2p_link: None,
			p2p_stats: None,
			p2p_post_chat_requested: false,
			resolution: Resolution::Source,
			quality_for: None,
			fps: 60,
			cursor: true,
			audio: cfg!(target_os = "macos"),
		}
	}
}
impl ScreenUi {
	pub(crate) fn has_preview_tile(&self) -> bool {
		self.preview.is_some() || self.preview_paused || self.preview_status.is_some()
	}

	pub(crate) fn launch(&mut self, state: &State) {
		let Some(call) = &state.voice.active else {
			return;
		};
		if self.busy {
			self.request = Some(Request::Stop);
			return;
		}
		self.context = Some((state.generation, call.channel, call.request));
		self.open = true;
		self.audio_apps = None;
		self.refresh_audio_apps = self.native_gamestream;
		self.selected = None;
		self.quality_for = None;
		self.sources.clear();
		if state.demo {
			self.sources = if cfg!(target_os = "macos") {
				vec![Source {
					id: SourceId::SystemPicker,
					name: "Choose with the macOS system picker".into(),
					width: 0,
					height: 0,
					refresh_hz: 0,
				}]
			} else {
				vec![
					Source {
						id: SourceId::Display(1),
						name: "Display 1 · Synthetic preview".into(),
						width: 2560,
						height: 1440,
						refresh_hz: 165,
					},
					Source {
						id: SourceId::Window(2),
						name: "Project notes · Synthetic window".into(),
						width: 1280,
						height: 720,
						refresh_hz: 60,
					},
				]
			};
			self.selected = self.sources.first().map(|source| source.id);
			self.status = "Offline preview · no screen is captured".into();
		} else {
			self.refresh_requested = true;
			self.status = "Looking for screens and windows…".into();
		}
	}
	fn selected_source(&self) -> Option<&Source> {
		self.sources
			.iter()
			.find(|source| Some(source.id) == self.selected)
	}

	fn geometry(&self) -> (u32, u32, u32) {
		self.selected_source().map_or((0, 0, 0), |source| {
			(source.width, source.height, source.refresh_hz)
		})
	}

	/// Whether the selected source is sized only after the system picker.
	fn sized_after_pick(&self) -> bool {
		self.selected_source()
			.is_some_and(|source| source.id.sized_after_pick())
	}

	fn resolutions(&self) -> Vec<Resolution> {
		let (width, height, _) = self.geometry();
		offered_resolutions(width, height, self.sized_after_pick())
			.filter(|resolution| {
				!(self.native_gamestream
					&& self.transport == ShareTransport::P2p
					&& *resolution == Resolution::Source)
			})
			.collect()
	}

	fn align_quality(&mut self) {
		let (_, _, refresh) = self.geometry();
		let offered = self.resolutions();
		if offered.is_empty() {
			return;
		}
		if self.quality_for.is_none() && self.quality_for != self.selected {
			self.resolution = preferred_resolution(&offered, self.transport);
		}
		self.quality_for = self.selected;
		if !offered.contains(&self.resolution) {
			self.resolution = preferred_resolution(&offered, self.transport);
		}
		let rates: Vec<_> = match self.transport {
			ShareTransport::P2p => offered_p2p_frame_rates(refresh).collect(),
			ShareTransport::Discord => offered_frame_rates(refresh).collect(),
		};
		if !rates.contains(&self.fps) {
			self.fps = rates
				.into_iter()
				.rev()
				.find(|fps| *fps <= self.fps)
				.unwrap_or(if self.transport == ShareTransport::P2p {
					60
				} else {
					30
				});
		}
	}

	fn settings(&self) -> Option<Settings> {
		let source = self.selected_source()?;
		let (width, height) = picture(
			self.resolution,
			source.width,
			source.height,
			source.id.sized_after_pick(),
		)?;
		let settings = Settings {
			source: source.id,
			width,
			height,
			fps: self.fps,
			cursor: self.cursor,
			audio: self.audio,
		};
		settings.valid().then_some(settings)
	}
	pub(super) fn show(&mut self, ctx: &egui::Context, state: &State) {
		let current = state
			.voice
			.active
			.as_ref()
			.filter(|c| c.phase != Phase::Failed)
			.map(|c| (state.generation, c.channel, c.request));
		if self.context.is_some() && current != self.context {
			self.preview = None;
			self.open = false;
			self.sources.clear();
			self.selected = None;
			self.quality_for = None;
			self.request = None;
			self.refresh_requested = false;
			self.sharing = false;
			self.started = None;
			self.p2p_link = None;
			self.p2p_stats = None;
			self.p2p_post_chat_requested = false;
		}
		if !self.open {
			return;
		}
		let mut cancel = false;
		let mut share = false;
		let response = crate::dialog::Dialog::new(
			"screen-share-settings",
			crate::i18n::translate("screen-show-share-your-screen"),
		)
		.subtitle(crate::i18n::translate(
			"screen-show-choose-what-people-in-this-call-can-see",
		))
		.width(520.0)
		.show(ctx, |d| {
			d.scroll(340.0, |ui| self.body(ui, state));
			d.footer(|ui| {
				let allowed = !state.demo
					&& self.supported
					&& !self.busy && self.settings().is_some()
					&& state.voice.active.as_ref().is_some_and(|call| {
						matches!(call.phase, Phase::Connected | Phase::Waiting)
							&& (self.transport == ShareTransport::P2p
								|| state.can_stream(call.channel))
					});
				ui.add_enabled_ui(allowed, |ui| {
					share = crate::dialog::action(
						ui,
						"screen-show-share-screen",
						crate::dialog::Action::Primary,
					)
					.clicked();
				});
				cancel |=
					crate::dialog::action(ui, "screen-show-cancel", crate::dialog::Action::Neutral)
						.clicked();
			});
		});
		cancel |= response.close;
		if share
			&& !cancel
			&& let Some(settings) = self.settings()
		{
			self.started = self.selected_source().map(|source| LiveShare {
				title: (!matches!(source.id, SourceId::SystemPicker | SourceId::Portal))
					.then(|| source.name.clone()),
				height: settings.height,
				fps: settings.fps,
				transport: self.transport,
			});
			self.request = Some(Request::Start {
				settings,
				transport: self.transport,
				bitrate: self.bitrate,
				post_to_chat: self.post_to_chat,
				audio_excluded: self.audio_excluded.keys().cloned().collect(),
			});
		}
		if cancel || share {
			self.open = false;
		}
	}

	fn audio_exclusion_picker(&mut self, ui: &mut egui::Ui) {
		ui.collapsing(crate::i18n::translate("screen-audio-exclusions"), |ui| {
			ui.add_enabled(false, egui::Checkbox::new(&mut true, "Serein P2P"));
			let text = match &self.audio_apps {
				None => "screen-audio-apps-loading",
				Some(Err(_)) => "screen-audio-apps-unavailable",
				Some(Ok(apps)) if apps.is_empty() => "screen-audio-apps-empty",
				Some(Ok(_)) => "screen-audio-apps-help",
			};
			ui.label(crate::i18n::translate(text));
			let mut apps = self.audio_excluded.clone();
			if let Some(Ok(playing)) = &self.audio_apps {
				apps.extend(playing.iter().cloned());
			}
			for (id, label) in apps {
				let mut excluded = self.audio_excluded.contains_key(&id);
				let can_select = excluded || self.audio_excluded.len() < 32;
				let checkbox = egui::Checkbox::new(&mut excluded, &label);
				let response = ui
					.push_id(&id, |ui| ui.add_enabled(can_select, checkbox))
					.inner;
				if response.on_hover_text(&id).changed() {
					if excluded {
						self.audio_excluded.insert(id, label);
					} else {
						self.audio_excluded.remove(&id);
					}
				}
			}
			if ui
				.button(crate::i18n::translate("screen-audio-apps-refresh"))
				.clicked()
			{
				self.refresh_audio_apps = true;
			}
		});
	}

	/// Source list, transport selector, and capture options.
	fn body(&mut self, ui: &mut egui::Ui, state: &State) {
		let colors = crate::design::palette(ui);
		ui.horizontal(|ui| {
			ui.label(crate::design::eyebrow(
				ui,
				crate::i18n::translate("screen-body-screen-or-window"),
				colors.muted,
			));
			ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
				if ui
					.add_enabled_ui(!state.demo && !cfg!(target_os = "linux"), |ui| {
						crate::design::text_action(
							ui,
							&crate::i18n::translate("screen-body-refresh"),
						)
					})
					.inner
					.clicked()
				{
					self.selected = None;
					self.quality_for = None;
					self.sources.clear();
					self.refresh_requested = true;
					self.status = "Looking for screens and windows…".into();
				}
			});
		});
		ui.add_space(6.0);
		egui::ScrollArea::vertical()
			.id_salt("screen-sources")
			.max_height(176.0)
			.show(ui, |ui| self.source_list(ui));
		ui.add_space(12.0);
		ui.label(crate::design::eyebrow(
			ui,
			crate::i18n::translate("screen-body-transport"),
			colors.muted,
		));
		ui.add_space(6.0);
		ui.horizontal_wrapped(|ui| {
			ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
			if segment(
				ui,
				"screen-body-transport-p2p",
				self.transport == ShareTransport::P2p,
			)
			.clicked()
			{
				self.transport = ShareTransport::P2p;
			}
			if segment(
				ui,
				"screen-body-transport-discord",
				self.transport == ShareTransport::Discord,
			)
			.clicked()
			{
				self.transport = ShareTransport::Discord;
			}
		});
		self.align_quality();
		let (_, _, refresh) = self.geometry();
		ui.add_space(12.0);
		ui.label(crate::design::eyebrow(
			ui,
			crate::i18n::translate("screen-body-quality"),
			colors.muted,
		));
		ui.add_space(6.0);
		ui.horizontal_wrapped(|ui| {
			ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
			for resolution in self.resolutions() {
				let label = match resolution {
					Resolution::Source => "screen-body-source".to_owned(),
					Resolution::Preset { height, .. } => format!("{height}p"),
				};
				if segment(ui, &label, self.resolution == resolution).clicked() {
					self.resolution = resolution;
				}
			}
		});
		ui.add_space(8.0);
		ui.label(crate::design::eyebrow(
			ui,
			crate::i18n::translate("screen-body-frame-rate"),
			colors.muted,
		));
		ui.add_space(6.0);
		ui.horizontal_wrapped(|ui| {
			ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
			let rates: Vec<u32> = match self.transport {
				ShareTransport::P2p => offered_p2p_frame_rates(refresh).collect(),
				ShareTransport::Discord => offered_frame_rates(refresh).collect(),
			};
			for fps in rates {
				if segment(ui, &format!("{fps} fps"), self.fps == fps).clicked() {
					self.fps = fps;
				}
			}
		});
		if self.transport == ShareTransport::P2p {
			ui.add_space(8.0);
			ui.label(crate::design::eyebrow(
				ui,
				crate::i18n::translate("screen-body-bitrate"),
				colors.muted,
			));
			ui.add_space(6.0);
			let auto_label = self
				.settings()
				.map(|s| format!("Auto (Moonlight · {} Mbps)", s.p2p_bit_rate() / 1_000_000));
			ui.horizontal_wrapped(|ui| {
				ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
				for option in P2pBitrate::ALL {
					let label = if option == P2pBitrate::Auto {
						auto_label.as_deref().unwrap_or(option.label())
					} else {
						option.label()
					};
					if segment(ui, label, self.bitrate == option).clicked() {
						self.bitrate = option;
					}
				}
			});
		}
		ui.add_space(4.0);
		ui.add(
			egui::Label::new(
				egui::RichText::new(crate::i18n::translate(
					if self.transport == ShareTransport::P2p && self.native_gamestream {
						"screen-body-gamestream-note"
					} else if self.transport == ShareTransport::P2p {
						"screen-body-p2p-note"
					} else {
						"screen-body-quality-selection-does-not-require-nitro"
					},
				))
				.size(12.0)
				.color(colors.muted),
			)
			.wrap(),
		);
		ui.add_space(10.0);
		let native = self.native_gamestream && self.transport == ShareTransport::P2p;
		if native {
			self.cursor = true;
		}
		ui.add_enabled_ui(!native, |ui| {
			crate::design::switch(
				ui,
				"screen-body-show-cursor",
				Some("screen-body-include-the-pointer-in-the-shared-video"),
				&mut self.cursor,
			);
		});
		if self.supported {
			ui.add_space(6.0);
			crate::design::switch(
				ui,
				"screen-body-share-system-audio",
				Some(if cfg!(target_os = "macos") {
					"screen-body-send-what-your-mac-plays-along-with-the-screen-serein"
				} else if cfg!(target_os = "windows") {
					"screen-body-share-the-shared-apps-sound-or-other-apps-for-a-screen"
				} else {
					"screen-body-share-sound-from-other-apps-even-when-sharing-one-window"
				}),
				&mut self.audio,
			);
			if native && self.audio {
				self.audio_exclusion_picker(ui);
			}
		}
		if self.transport == ShareTransport::P2p {
			ui.add_space(6.0);
			crate::design::switch(
				ui,
				"screen-body-post-p2p-invite",
				Some("screen-body-post-p2p-invite-desc"),
				&mut self.post_to_chat,
			);
		}
		ui.add_space(4.0);
		ui.add(
			egui::Label::new(
				egui::RichText::new(crate::i18n::translate(
					"screen-body-your-call-microphone-keeps-its-current-settings",
				))
				.size(12.0)
				.color(colors.muted),
			)
			.wrap(),
		);
		if !self.status.is_empty() {
			ui.add_space(10.0);
			egui::Frame::new()
				.fill(colors.base)
				.corner_radius(8)
				.inner_margin(egui::Margin::symmetric(12, 10))
				.show(ui, |ui| {
					ui.set_width(ui.available_width());
					ui.add(
						egui::Label::new(
							egui::RichText::new(&*self.status)
								.size(12.0)
								.color(colors.muted),
						)
						.wrap(),
					);
				});
		}
	}

	/// Selectable source rows; the caller bounds the height so options stay visible.
	fn source_list(&mut self, ui: &mut egui::Ui) {
		let colors = crate::design::palette(ui);
		if self.sources.is_empty() {
			egui::Frame::new()
				.fill(colors.base)
				.corner_radius(8)
				.inner_margin(egui::Margin::symmetric(12, 14))
				.show(ui, |ui| {
					ui.set_width(ui.available_width());
					ui.add(
						egui::Label::new(
							egui::RichText::new(crate::i18n::translate(
								"screen-source-list-no-screens-or-windows-are-available-yet",
							))
							.size(13.0)
							.color(colors.muted),
						)
						.wrap(),
					);
				});
		}
		for source in &self.sources {
			let selected = self.selected == Some(source.id);
			let (rect, response) = ui
				.allocate_exact_size(egui::vec2(ui.available_width(), 48.0), egui::Sense::click());
			let fill = if selected {
				colors.accent.gamma_multiply(0.18)
			} else if response.hovered() || response.has_focus() {
				colors.hover
			} else {
				colors.base
			};
			ui.painter().rect_filled(rect, 8, fill);
			if selected {
				ui.painter().rect_stroke(
					rect,
					8,
					egui::Stroke::new(1.0, colors.accent),
					egui::StrokeKind::Inside,
				);
			}
			let display = matches!(source.id, SourceId::Display(_) | SourceId::X11Desktop);
			crate::icons::paint(
				ui.painter(),
				if display {
					crate::icons::Icon::Television
				} else {
					crate::icons::Icon::ScreenShare
				},
				egui::Rect::from_center_size(
					egui::pos2(rect.left() + 26.0, rect.center().y),
					egui::Vec2::splat(20.0),
				),
				if selected {
					colors.accent
				} else {
					colors.muted
				},
			);
			let text_left = rect.left() + 46.0;
			let text_width = (rect.right() - 36.0 - text_left).max(40.0);
			let source_name = if source.id == SourceId::SystemPicker {
				crate::i18n::translate("screen-macos-system-picker")
			} else {
				source.name.clone()
			};
			let name = ui.painter().layout(
				source_name.clone(),
				egui::FontId::new(14.0, crate::design::medium_family(ui.ctx())),
				colors.text_strong,
				text_width,
			);
			let kind = ui.painter().layout_no_wrap(
				match source.id {
					SourceId::Display(_) | SourceId::X11Desktop => "Screen".to_owned(),
					SourceId::Window(_) => "Window".to_owned(),
					SourceId::SystemPicker => {
						crate::i18n::translate("screen-macos-system-picker-kind")
					}
					#[allow(unreachable_patterns)] // Portal may be absent outside Linux.
					_ => "System permission dialog".to_owned(),
				},
				egui::FontId::proportional(11.0),
				colors.muted,
			);
			let total = name.size().y + kind.size().y;
			let mut y = rect.center().y - total * 0.5;
			ui.painter()
				.galley(egui::pos2(text_left, y), name, colors.text_strong);
			y += total - kind.size().y;
			ui.painter()
				.galley(egui::pos2(text_left, y), kind, colors.muted);
			if selected {
				crate::icons::paint(
					ui.painter(),
					crate::icons::Icon::Check,
					egui::Rect::from_center_size(
						egui::pos2(rect.right() - 20.0, rect.center().y),
						egui::Vec2::splat(16.0),
					),
					colors.accent,
				);
			}
			response.widget_info(|| {
				egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, &source_name)
			});
			if response.clicked() {
				self.selected = Some(source.id);
			}
			ui.add_space(4.0);
		}
	}
}

fn preferred_resolution(offered: &[Resolution], transport: ShareTransport) -> Resolution {
	if transport == ShareTransport::P2p {
		return offered
			.iter()
			.copied()
			.find(|item| matches!(item, Resolution::Preset { height: 1080, .. }))
			.unwrap_or(offered[offered.len() - 1]);
	}
	if cfg!(target_os = "linux") {
		offered
			.iter()
			.copied()
			.find(|item| matches!(item, Resolution::Preset { height: 720, .. }))
			.unwrap_or(offered[offered.len() - 1])
	} else {
		// Source when the size is known, otherwise the largest preset (listed last).
		offered[offered.len() - 1]
	}
}

/// Compact segmented choice used by the quality and frame-rate rows.
fn segment(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
	let label = crate::i18n::translate_if_key(label);
	let colors = crate::design::palette(ui);
	// The galley keeps the colour it is laid out in, so it must be the one painted.
	let color = if selected {
		colors.accent_text
	} else {
		colors.text_strong
	};
	let galley = ui.painter().layout_no_wrap(
		label.to_owned(),
		egui::FontId::new(
			13.0,
			if selected {
				crate::design::ink_family(
					ui,
					crate::design::Weight::Medium,
					colors.accent_text,
					colors.accent,
				)
			} else {
				crate::design::medium_family(ui.ctx())
			},
		),
		color,
	);
	let (rect, response) = ui.allocate_exact_size(
		egui::vec2(galley.size().x + 24.0, 32.0),
		egui::Sense::click(),
	);
	let fill = if selected {
		colors.accent
	} else if response.hovered() || response.has_focus() {
		colors.hover
	} else {
		colors.base
	};
	ui.painter().rect_filled(rect, 8, fill);
	ui.painter().galley(
		egui::pos2(
			rect.center().x - galley.size().x * 0.5,
			rect.center().y - galley.size().y * 0.5,
		),
		galley,
		color,
	);
	response.widget_info(|| {
		egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, &label)
	});
	response
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn stale_source_cannot_start_capture() {
		let mut picker = ScreenUi {
			selected: Some(SourceId::Window(7)),
			..Default::default()
		};
		assert!(picker.settings().is_none());
		picker.sources.push(Source {
			id: SourceId::Window(7),
			name: "Synthetic window".into(),
			width: 1920,
			height: 1080,
			refresh_hz: 60,
		});
		assert!(picker.settings().is_some());
		picker.sources.clear();
		assert!(picker.settings().is_none());
	}

	#[test]
	fn quality_row_runs_from_480p_to_source_for_any_source_size() {
		let heights = |offered: &[Resolution]| -> Vec<u32> {
			offered
				.iter()
				.map(|resolution| match resolution {
					Resolution::Source => 0,
					Resolution::Preset { height, .. } => *height,
				})
				.collect()
		};
		// Like Discord, every choice is offered even for a smaller source.
		let offered: Vec<_> = offered_resolutions(1280, 720, false).collect();
		assert_eq!(heights(&offered), [480, 720, 1080, 1440, 2160, 0]);
		assert_eq!(
			preferred_resolution(&offered, ShareTransport::Discord),
			if cfg!(target_os = "linux") {
				Resolution::Preset {
					width: 1280,
					height: 720,
				}
			} else {
				Resolution::Source
			}
		);
		assert_eq!(
			preferred_resolution(&offered, ShareTransport::P2p),
			Resolution::Preset {
				width: 1920,
				height: 1080,
			}
		);
		// The Linux portal is sized after the pick, so it offers them all too.
		let portal: Vec<_> = offered_resolutions(0, 0, true).collect();
		assert_eq!(heights(&portal), [480, 720, 1080, 1440, 2160, 0]);
		// Other unknown sizes (macOS picker, whole X11 desktop) keep the 1080p cap.
		let unknown: Vec<_> = offered_resolutions(0, 0, false).collect();
		assert_eq!(heights(&unknown), [480, 720, 1080]);
	}

	#[test]
	fn presets_bound_the_picture_without_upscaling() {
		let preset = |width, height| Resolution::Preset { width, height };
		// A 1080p window shared at 1440p or 2160p keeps its native size.
		assert_eq!(
			picture(preset(2560, 1440), 1920, 1080, false),
			Some((1920, 1080))
		);
		assert_eq!(
			picture(preset(3840, 2160), 1919, 1081, false),
			Some((1918, 1080))
		);
		// A larger source is scaled into the preset at its own aspect ratio, so neither an
		// ultrawide display nor a portrait window is letterboxed into 16:9 (issue #1050).
		assert_eq!(
			picture(preset(1920, 1080), 2560, 1440, false),
			Some((1920, 1080))
		);
		assert_eq!(
			picture(preset(1920, 1080), 5120, 1440, false),
			Some((1920, 540))
		);
		assert_eq!(
			picture(preset(1920, 1080), 1080, 2400, false),
			Some((486, 1080))
		);
		// Scaled edges round to the nearest even pixel, and a sliver stays encodable.
		assert_eq!(
			picture(preset(854, 480), 1920, 1080, false),
			Some((854, 480))
		);
		assert_eq!(picture(preset(854, 480), 1024, 16, false), Some((854, 16)));
		assert_eq!(
			picture(Resolution::Source, 2560, 1440, false),
			Some((2560, 1440))
		);
		// The portal sends the bound; the worker narrows it to the picked display.
		assert_eq!(picture(Resolution::Source, 0, 0, true), Some((3840, 2160)));
		assert_eq!(picture(preset(2560, 1440), 0, 0, true), Some((2560, 1440)));
		assert_eq!(picture(preset(2560, 1440), 0, 0, false), None);
		assert_eq!(picture(Resolution::Source, 0, 0, false), None);
		let bound = Settings {
			source: SourceId::Portal,
			width: 3840,
			height: 2160,
			fps: 30,
			cursor: true,
			audio: false,
		};
		let picked = bound.fitted_to(2560, 1440);
		assert_eq!((picked.width, picked.height), (2560, 1440));
		assert!(picked.bit_rate() < bound.bit_rate());
		// A picked display larger than the bound keeps its shape; an unknown one keeps the bound.
		let ultrawide = bound.fitted_to(5120, 1440);
		assert_eq!((ultrawide.width, ultrawide.height), (3840, 1080));
		let full_hd = Settings {
			width: 1920,
			height: 1080,
			..bound
		};
		let fitted = full_hd.fitted_to(3440, 1440);
		assert_eq!((fitted.width, fitted.height), (1920, 804));
		assert_eq!(bound.fitted_to(0, 0).width, 3840);
	}

	#[test]
	fn system_picker_offers_every_choice_and_starts_with_the_bound() {
		let mut picker = ScreenUi {
			selected: Some(SourceId::Portal),
			sources: vec![Source {
				id: SourceId::Portal,
				name: "Choose in the system picker".into(),
				width: 0,
				height: 0,
				refresh_hz: 0,
			}],
			..Default::default()
		};
		picker.align_quality();
		picker.resolution = Resolution::Source;
		let settings = picker.settings().unwrap();
		assert_eq!((settings.width, settings.height), (3840, 2160));
		picker.resolution = Resolution::Preset {
			width: 2560,
			height: 1440,
		};
		let settings = picker.settings().unwrap();
		assert_eq!((settings.width, settings.height), (2560, 1440));
	}
}
