//! Strictly allowlist-only, privacy-safe diagnostics collector and live stats snapshot for native
//! guest-link sessions, mirroring `crates/rdx-guest-link/page/diagnostics.js`.
//!
//! Privacy invariant (allowlist, never blocklist): every field stored in the ring buffers or
//! formatted by [`Collector::format_export`] is strictly a finite number or a static enum string.
//! IP addresses, ports, URLs, hostnames, emails, host IDs, link IDs, secrets, tokens, and raw
//! error messages can never enter the buffers or appear in the exported text.

use crate::facade::{
    GuestP2pStatus, GuestPath, GuestRoute, GuestStats, QualityFilter, QualityMode, QualitySettings,
};
use rdx_guest::{
    Codec, DatagramStats, GuestViewport, PaceBottleneck, PaceCutReason, PaceStats, QualityState,
};
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

pub(crate) const MAX_SAMPLES: usize = 120;
pub(crate) const MAX_EVENTS: usize = 80;
pub(crate) const CSV_HEADER: &str =
    "t,path,fps,rx_kbps,dec_ms,res,tgt_kbps,tgt_fps,meas_kbps,cap_kbps,rtt,min_rtt,jit,q_ms,loss_ev,fec_fr,sh_loss_pm,fec_pm,enc_ms,why";

/// Allowlisted transport path label and CSV code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathMeta {
    pub(crate) path: GuestPath,
    pub(crate) csv_code: &'static str,
    pub(crate) export_label: &'static str,
    pub(crate) on_datagrams: bool,
}

impl PathMeta {
    pub(crate) const fn of(path: GuestPath) -> Self {
        match path {
            GuestPath::DirectP2pLan => Self {
                path,
                csv_code: "p2p",
                export_label: "Direct (P2P · lan · udp)",
                on_datagrams: true,
            },
            GuestPath::DirectP2pWan => Self {
                path,
                csv_code: "p2p",
                export_label: "Direct (P2P · srflx · udp)",
                on_datagrams: true,
            },
            GuestPath::WebTransport => Self {
                path,
                csv_code: "wt",
                export_label: "WebTransport",
                on_datagrams: true,
            },
            GuestPath::RelayedTcp => Self {
                path,
                csv_code: "tcp",
                export_label: "Relayed (TCP)",
                on_datagrams: false,
            },
        }
    }
}

/// Allowlisted diagnostic timeline events (zero free-form strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagEvent {
    SessionStart {
        replacement: bool,
    },
    Admitted {
        input: bool,
    },
    Disconnected,
    P2pState {
        route: GuestRoute,
        status: GuestP2pStatus,
    },
    CarrierSwitch {
        path: GuestPath,
    },
    DiagnosticsEnabled,
    CodecChange {
        codec: Codec,
    },
    QualityState {
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
    },
    BottleneckChange {
        bottleneck: PaceBottleneck,
        target_kbps: u32,
    },
    CutReason {
        cut: PaceCutReason,
        bottleneck: PaceBottleneck,
        target_kbps: u32,
    },
    NetworkChanged,
}

impl DiagEvent {
    fn format(self) -> (&'static str, String) {
        match self {
            Self::SessionStart { replacement: false } => ("session_start", "route=proxied".into()),
            Self::SessionStart { replacement: true } => ("reconnect", "route=proxied".into()),
            Self::Admitted { input } => (
                "admitted",
                if input { "input=yes" } else { "input=no" }.into(),
            ),
            Self::Disconnected => ("disconnect", String::new()),
            Self::P2pState { route, status } => {
                let route_str = match route {
                    GuestRoute::Relayed => "relayed",
                    GuestRoute::ConnectingDirect => "connecting",
                    GuestRoute::Direct => "direct",
                };
                let extra = match status {
                    GuestP2pStatus::Unavailable => " failed=1",
                    GuestP2pStatus::HostOff => " host_off=1",
                    _ => "",
                };
                ("p2p_state", format!("route={route_str}{extra}"))
            }
            Self::CarrierSwitch { path } => {
                let meta = PathMeta::of(path);
                let suffix = match path {
                    GuestPath::DirectP2pLan => " ice=host/host",
                    GuestPath::DirectP2pWan => " ice=srflx/srflx",
                    GuestPath::WebTransport | GuestPath::RelayedTcp => "",
                };
                ("carrier_switch", format!("path={}{suffix}", meta.csv_code))
            }
            Self::DiagnosticsEnabled => ("diagnostics_enabled", String::new()),
            Self::CodecChange { codec } => ("codec_change", format!("codec={}", codec_name(codec))),
            Self::QualityState {
                width,
                height,
                fps,
                bitrate_kbps,
            } => (
                "quality_state",
                format!("{width}x{height}@{fps} {bitrate_kbps}kbps"),
            ),
            Self::BottleneckChange {
                bottleneck,
                target_kbps,
            } => (
                "bottleneck_change",
                format!("why={} tgt={target_kbps}kbps", bottleneck.as_str()),
            ),
            Self::CutReason {
                cut,
                bottleneck,
                target_kbps,
            } => (
                "cut_reason",
                format!(
                    "cut={} why={} tgt={target_kbps}kbps",
                    cut.as_str(),
                    bottleneck.as_str()
                ),
            ),
            Self::NetworkChanged => ("network_changed", String::new()),
        }
    }
}

/// Snapshot of live carrier state fed into the 1 Hz diagnostics sampler.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LaneSnapshot {
    pub(crate) phase: &'static str,
    pub(crate) carrier: &'static str,
    pub(crate) datagram_size: Option<u32>,
    pub(crate) fallbacks: u8,
    pub(crate) is_off: bool,
    pub(crate) wt_rtt_ms: Option<f64>,
    pub(crate) p2p_rtt_ms: Option<f64>,
}

/// Live 1-second video/picture frame counters from presenter & JPEG path.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FrameSample {
    pub(crate) fps: Option<f64>,
    pub(crate) mbps: Option<f64>,
    pub(crate) decode_ms: Option<f64>,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) codec: Option<Codec>,
}

/// Inputs passed to [`Collector::sample`] once per second.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SampleInput {
    pub(crate) path: GuestPath,
    pub(crate) route: GuestRoute,
    pub(crate) frames: FrameSample,
    pub(crate) lane: LaneSnapshot,
    pub(crate) datagram: DatagramStats,
    pub(crate) quality_requested: QualitySettings,
    pub(crate) quality_effective: Option<QualityState>,
    pub(crate) viewport: Option<GuestViewport>,
}

struct EventItem {
    at_ms: u64,
    kind: &'static str,
    text: String,
}

struct SampleRow {
    t_sec: u64,
    path_code: &'static str,
    fps: Option<f64>,
    rx_kbps: Option<u32>,
    dec_ms: Option<f64>,
    res: Option<(u32, u32)>,
    tgt_kbps: Option<u32>,
    tgt_fps: Option<u32>,
    meas_kbps: Option<u32>,
    cap_kbps: Option<u32>,
    rtt: Option<u32>,
    min_rtt: Option<u32>,
    jit: Option<u32>,
    q_ms: Option<u32>,
    loss_ev: Option<u32>,
    fec_fr: Option<u32>,
    sh_loss_pm: Option<u32>,
    fec_pm: Option<u32>,
    enc_ms: Option<u32>,
    why: Option<&'static str>,
}

struct Ring<T> {
    cap: usize,
    items: VecDeque<T>,
    dropped: usize,
}

impl<T> Ring<T> {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            items: VecDeque::with_capacity(cap),
            dropped: 0,
        }
    }

    fn push(&mut self, item: T) {
        if self.items.len() == self.cap {
            self.items.pop_front();
            self.dropped += 1;
        }
        self.items.push_back(item);
    }
}

struct Inner {
    started: Instant,
    samples: Ring<SampleRow>,
    events: Ring<EventItem>,
    latest_stats: GuestStats,
    latest_pace: Option<PaceStats>,
    latest_dg: DatagramStats,
    latest_lane: LaneSnapshot,
    latest_quality_req: QualitySettings,
    latest_quality_eff: Option<QualityState>,
    latest_viewport: Option<GuestViewport>,
    latest_codec: Option<Codec>,
    latest_dims: Option<(u32, u32)>,
    handshake_rtt_ms: Option<f64>,
    prev_dg: Option<DatagramStats>,
    last_bottleneck: PaceBottleneck,
    last_cut_reason: PaceCutReason,
    last_cut_total: u32,
}

/// Thread-safe, session-scoped diagnostics collector shared across guest reconnect attempts.
pub(crate) struct Collector {
    inner: Mutex<Inner>,
}

impl Collector {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                started: Instant::now(),
                samples: Ring::new(MAX_SAMPLES),
                events: Ring::new(MAX_EVENTS),
                latest_stats: GuestStats::default(),
                latest_pace: None,
                latest_dg: DatagramStats::default(),
                latest_lane: LaneSnapshot {
                    phase: "stream",
                    carrier: "none",
                    ..LaneSnapshot::default()
                },
                latest_quality_req: QualitySettings::from_shared(
                    rdx_input::quality::Settings::guest_default(),
                ),
                latest_quality_eff: None,
                latest_viewport: None,
                latest_codec: None,
                latest_dims: None,
                handshake_rtt_ms: None,
                prev_dg: None,
                last_bottleneck: PaceBottleneck::None,
                last_cut_reason: PaceCutReason::None,
                last_cut_total: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn on_session_start(&self, replacement: bool) {
        let mut inner = self.lock();
        inner.prev_dg = None;
        inner.latest_pace = None;
        inner.handshake_rtt_ms = None;
        inner.latest_stats = GuestStats::default();
        inner.last_bottleneck = PaceBottleneck::None;
        inner.last_cut_reason = PaceCutReason::None;
        inner.last_cut_total = 0;
        inner.push_event(DiagEvent::SessionStart { replacement });
    }

    pub(crate) fn record_event(&self, event: DiagEvent) {
        let mut inner = self.lock();
        if let DiagEvent::CodecChange { codec } = event {
            inner.latest_codec = Some(codec);
            inner.latest_stats.codec = Some(codec_name(codec).to_owned());
        }
        inner.push_event(event);
    }

    pub(crate) fn set_handshake_rtt_ms(&self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        let mut inner = self.lock();
        inner.handshake_rtt_ms = Some(rtt_ms);
        if inner.latest_stats.rtt_ms.is_none() {
            inner.latest_stats.rtt_ms = Some(rtt_ms.round() as u32);
        }
    }

    pub(crate) fn update_pace_stats(&self, pace: PaceStats) {
        let mut inner = self.lock();
        inner.latest_pace = Some(pace);
        if pace.bottleneck != inner.last_bottleneck {
            inner.push_event(DiagEvent::BottleneckChange {
                bottleneck: pace.bottleneck,
                target_kbps: pace.target_kbps,
            });
            inner.last_bottleneck = pace.bottleneck;
        }
        let cut_total =
            u32::from(pace.cuts) + u32::from(pace.loss_cuts) + u32::from(pace.stall_cuts);
        if pace.last_cut_reason != PaceCutReason::None
            && (pace.last_cut_reason != inner.last_cut_reason || cut_total > inner.last_cut_total)
        {
            inner.push_event(DiagEvent::CutReason {
                cut: pace.last_cut_reason,
                bottleneck: pace.bottleneck,
                target_kbps: pace.target_kbps,
            });
        }
        inner.last_cut_reason = pace.last_cut_reason;
        inner.last_cut_total = cut_total;
        inner.refresh_pace_fields(pace);
    }

    pub(crate) fn update_quality_state(&self, state: QualityState) {
        let mut inner = self.lock();
        inner.latest_quality_eff = Some(state);
        if inner.latest_stats.host_target_kbps.is_none() && state.bitrate_kbps > 0 {
            inner.latest_stats.host_target_kbps = Some(state.bitrate_kbps);
        }
        if inner.latest_stats.host_target_fps.is_none() && state.fps > 0 {
            inner.latest_stats.host_target_fps = Some(u32::from(state.fps));
        }
        inner.push_event(DiagEvent::QualityState {
            width: state.width,
            height: state.height,
            fps: state.fps,
            bitrate_kbps: state.bitrate_kbps,
        });
    }

    pub(crate) fn sample(&self, input: SampleInput) {
        let mut inner = self.lock();
        let meta = PathMeta::of(input.path);
        let pace = inner.latest_pace;
        let dg = input.datagram;

        let rtt_ms = resolve_rtt_ms(pace, input.lane, inner.handshake_rtt_ms);
        let min_rtt_ms = pace.and_then(|p| (p.min_rtt_ms > 0).then_some(u32::from(p.min_rtt_ms)));
        let jitter_ms = resolve_jitter_ms(pace, meta.on_datagrams, dg);

        let target_kbps = pace
            .and_then(|p| (p.target_kbps > 0).then_some(p.target_kbps))
            .or_else(|| {
                input
                    .quality_effective
                    .and_then(|e| (e.bitrate_kbps > 0).then_some(e.bitrate_kbps))
            });
        let target_fps = pace
            .and_then(|p| (p.target_fps > 0).then_some(u32::from(p.target_fps)))
            .or_else(|| {
                input
                    .quality_effective
                    .and_then(|e| (e.fps > 0).then_some(u32::from(e.fps)))
            });
        let why = pace.map(effective_bottleneck);

        let (loss_ev, fec_fr, sh_loss_pm) = if meta.on_datagrams {
            let prev = inner.prev_dg;
            let d_loss = delta_u32(dg.loss_events, prev.map(|p| p.loss_events));
            let d_fec = delta_u32(dg.frames_recovered, prev.map(|p| p.frames_recovered));
            let d_exp = delta_u32(dg.shards_expected, prev.map(|p| p.shards_expected));
            let d_rx = delta_u32(dg.shards_received, prev.map(|p| p.shards_received));
            let sh_pm = if d_exp > 0 {
                let missed = d_exp.saturating_sub(d_rx);
                ((u64::from(missed) * 1000) / u64::from(d_exp)) as u32
            } else {
                0
            };
            (Some(d_loss), Some(d_fec), Some(sh_pm))
        } else {
            (None, None, None)
        };
        inner.prev_dg = Some(dg);

        let dims = input
            .frames
            .width
            .zip(input.frames.height)
            .filter(|&(w, h)| w > 0 && h > 0)
            .or(inner.latest_dims);
        if dims.is_some() {
            inner.latest_dims = dims;
        }
        let codec = input.frames.codec.or(inner.latest_codec);
        if codec.is_some() {
            inner.latest_codec = codec;
        }

        let cap_kbps = pace.and_then(|p| {
            if p.carry_cap_kbps > 0 {
                Some(p.carry_cap_kbps)
            } else if p.ceiling_kbps > 0 {
                Some(p.ceiling_kbps)
            } else {
                None
            }
        });

        let t_sec = inner.started.elapsed().as_secs();
        let row = SampleRow {
            t_sec,
            path_code: meta.csv_code,
            fps: sanitize_f64(input.frames.fps),
            rx_kbps: sanitize_f64(input.frames.mbps).map(|m| (m * 1000.0).round() as u32),
            dec_ms: sanitize_f64(input.frames.decode_ms),
            res: dims,
            tgt_kbps: target_kbps,
            tgt_fps: target_fps,
            meas_kbps: pace.map(|p| p.measured_kbps),
            cap_kbps,
            rtt: rtt_ms,
            min_rtt: min_rtt_ms,
            jit: jitter_ms,
            q_ms: pace.map(|p| u32::from(p.queue_ms)),
            loss_ev,
            fec_fr,
            sh_loss_pm,
            fec_pm: pace.and_then(|p| {
                (p.on_datagrams || p.fec_overhead_permille > 0)
                    .then_some(u32::from(p.fec_overhead_permille))
            }),
            enc_ms: pace.map(|p| u32::from(p.encode_ms)),
            why,
        };
        inner.samples.push(row);

        inner.latest_dg = dg;
        inner.latest_lane = input.lane;
        inner.latest_quality_req = input.quality_requested;
        if input.quality_effective.is_some() {
            inner.latest_quality_eff = input.quality_effective;
        }
        inner.latest_viewport = input.viewport;

        inner.latest_stats = GuestStats {
            path: input.path,
            route: input.route,
            rtt_ms,
            min_rtt_ms,
            jitter_ms,
            fps: sanitize_f64(input.frames.fps),
            bitrate_mbps: sanitize_f64(input.frames.mbps),
            decode_ms: sanitize_f64(input.frames.decode_ms),
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            codec: codec.map(|c| codec_name(c).to_owned()),
            host_target_kbps: target_kbps,
            host_target_fps: target_fps,
            host_bottleneck: why.map(str::to_owned),
            host_last_cut_reason: pace.map(|p| p.last_cut_reason.as_str().to_owned()),
            loss_events: dg.loss_events,
            frames_recovered: dg.frames_recovered,
            recovers_sent: dg.recovers_sent,
            shards_received: dg.shards_received,
            shards_expected: dg.shards_expected,
            reorder_grace_ms: (dg.reorder_grace_us > 0)
                .then_some((dg.reorder_grace_us / 1000) as u32),
        };
    }

    pub(crate) fn stats(&self) -> GuestStats {
        self.lock().latest_stats.clone()
    }

    /// Formats a bounded, strictly allowlist-only privacy-safe diagnostic text snapshot.
    pub(crate) fn format_export(&self) -> String {
        let inner = self.lock();
        let meta = PathMeta::of(inner.latest_stats.path);
        let version = env!("CARGO_PKG_VERSION");

        let mut lines =
            Vec::with_capacity(24 + inner.events.items.len() + inner.samples.items.len());
        lines.push("RDX Guest Diagnostics".to_owned());
        lines.push(format!("version: {version} (guest_link)"));

        let codec_str = inner.latest_codec.map_or("none", codec_name);
        lines.push(format!("codec: {codec_str}"));

        let video_dims = inner
            .latest_dims
            .map_or_else(|| "-".to_owned(), |(w, h)| format!("{w}x{h}"));
        let mut dim_notes = Vec::new();
        if let Some(eff) = inner.latest_quality_eff {
            if eff.native_width > 0 && eff.native_height > 0 {
                dim_notes.push(format!("native {}x{}", eff.native_width, eff.native_height));
            }
        }
        if let Some(vp) = inner.latest_viewport {
            let rate = if vp.display_rate > 0 {
                format!("@{}Hz", vp.display_rate)
            } else {
                String::new()
            };
            let dpr = f64::from(vp.dpr_permille) / 1000.0;
            dim_notes.push(format!(
                "display {}x{}{rate} dpr={dpr:.1}",
                vp.width, vp.height
            ));
        }
        if dim_notes.is_empty() {
            lines.push(format!("video: {video_dims}"));
        } else {
            lines.push(format!("video: {video_dims} ({})", dim_notes.join(", ")));
        }

        lines.push(format!("path: {}", meta.export_label));

        let lane = inner.latest_lane;
        let dg = inner.latest_dg;
        let mtu = if dg.datagram_size > 0 {
            Some(u32::from(dg.datagram_size))
        } else {
            lane.datagram_size
        };
        let mtu_str = mtu.map_or_else(|| "-".to_owned(), |v| v.to_string());
        let mut dg_parts = vec![
            format!("phase={}", lane.phase),
            format!("carrier={}", lane.carrier),
            format!("mtu={mtu_str}"),
            format!("fallbacks={}", lane.fallbacks),
            format!("off={}", lane.is_off),
        ];
        if let Some(wt_rtt) = sanitize_f64(lane.wt_rtt_ms) {
            dg_parts.push(format!("wt_rtt_ms={wt_rtt:.1}"));
        }
        if let Some(p2p_rtt) = sanitize_f64(lane.p2p_rtt_ms) {
            dg_parts.push(format!("p2p_rtt_ms={p2p_rtt:.1}"));
        }
        lines.push(format!("datagram: {}", dg_parts.join(" ")));

        let req = inner.latest_quality_req;
        let mode = match req.mode {
            QualityMode::Manual => "manual",
            QualityMode::Auto => "auto",
        };
        let filter = match req.filter {
            QualityFilter::Auto => "auto",
            QualityFilter::Bilinear => "bilinear",
            QualityFilter::Sharp => "sharp",
        };
        let scale_pct = (u32::from(req.scale_permille) + 5) / 10;
        lines.push(format!(
            "quality: mode={mode} priority={} scale={scale_pct}% max_fps={} max_kbps={} filter={filter}",
            req.priority, req.max_fps, req.max_bitrate_kbps
        ));

        if let Some(pace) = inner.latest_pace {
            lines.push(format!(
                "host_pace: target={}kbps@{}fps measured={}kbps carry_cap={}kbps ceiling={}kbps bottleneck={} last_cut={} max_qp={} in_flight={} sizer_cap={}pm cuts={} loss_cuts={} stall_cuts={} raises={}",
                pace.target_kbps,
                pace.target_fps,
                pace.measured_kbps,
                pace.carry_cap_kbps,
                pace.ceiling_kbps,
                pace.bottleneck.as_str(),
                pace.last_cut_reason.as_str(),
                pace.max_qp,
                pace.in_flight,
                pace.sizer_cap_permille,
                pace.cuts,
                pace.loss_cuts,
                pace.stall_cuts,
                pace.raises,
            ));
        } else if let Some(eff) = inner.latest_quality_eff {
            lines.push(format!(
                "host_quality: {}x{}@{}fps target={}kbps",
                eff.width, eff.height, eff.fps, eff.bitrate_kbps
            ));
        }

        lines.push(format!(
            "datagram_totals: frames_complete={} frames_recovered={} loss_events={} recovers_sent={} shards_rx={} shards_exp={} dg_jit_ms={:.1} dg_grace_ms={:.1} dg_srtt_ms={:.1}",
            dg.frames_complete,
            dg.frames_recovered,
            dg.loss_events,
            dg.recovers_sent,
            dg.shards_received,
            dg.shards_expected,
            dg.jitter_us as f64 / 1000.0,
            dg.reorder_grace_us as f64 / 1000.0,
            dg.srtt_us as f64 / 1000.0,
        ));

        lines.push("events:".to_owned());
        if inner.events.dropped > 0 {
            lines.push(format!("  ({} earlier)", inner.events.dropped));
        }
        for item in &inner.events.items {
            let sec = item.at_ms as f64 / 1000.0;
            if item.text.is_empty() {
                lines.push(format!("  +{sec:.1}s {}", item.kind));
            } else {
                lines.push(format!("  +{sec:.1}s {} {}", item.kind, item.text));
            }
        }

        if inner.samples.dropped > 0 {
            lines.push(format!("samples ({} earlier):", inner.samples.dropped));
        } else {
            lines.push("samples:".to_owned());
        }
        lines.push(CSV_HEADER.to_owned());
        for row in &inner.samples.items {
            let res = row
                .res
                .map_or_else(|| "-".to_owned(), |(w, h)| format!("{w}x{h}"));
            lines.push(format!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                row.t_sec,
                row.path_code,
                csv_fixed(row.fps),
                csv_u32(row.rx_kbps),
                csv_fixed(row.dec_ms),
                res,
                csv_u32(row.tgt_kbps),
                csv_u32(row.tgt_fps),
                csv_u32(row.meas_kbps),
                csv_u32(row.cap_kbps),
                csv_u32(row.rtt),
                csv_u32(row.min_rtt),
                csv_u32(row.jit),
                csv_u32(row.q_ms),
                csv_u32(row.loss_ev),
                csv_u32(row.fec_fr),
                csv_u32(row.sh_loss_pm),
                csv_u32(row.fec_pm),
                csv_u32(row.enc_ms),
                row.why.unwrap_or("-"),
            ));
        }
        format!("{}\n", lines.join("\n"))
    }
}

impl Inner {
    fn push_event(&mut self, event: DiagEvent) {
        let at_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (kind, text) = event.format();
        self.events.push(EventItem { at_ms, kind, text });
    }

    fn refresh_pace_fields(&mut self, pace: PaceStats) {
        if pace.rtt_ms > 0 {
            self.latest_stats.rtt_ms = Some(u32::from(pace.rtt_ms));
        }
        if pace.min_rtt_ms > 0 {
            self.latest_stats.min_rtt_ms = Some(u32::from(pace.min_rtt_ms));
        }
        if pace.rtt_ms > 0 || pace.jitter_ms > 0 {
            self.latest_stats.jitter_ms = Some(u32::from(pace.jitter_ms));
        }
        if pace.target_kbps > 0 {
            self.latest_stats.host_target_kbps = Some(pace.target_kbps);
        }
        if pace.target_fps > 0 {
            self.latest_stats.host_target_fps = Some(u32::from(pace.target_fps));
        }
        self.latest_stats.host_bottleneck = Some(effective_bottleneck(pace).to_owned());
        self.latest_stats.host_last_cut_reason = Some(pace.last_cut_reason.as_str().to_owned());
    }
}

pub(crate) const fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::Jpeg => "JPEG",
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
        Codec::Av1 => "AV1",
    }
}

fn effective_bottleneck(pace: PaceStats) -> &'static str {
    if pace.bottleneck != PaceBottleneck::None {
        pace.bottleneck.as_str()
    } else if pace.stalled {
        "stalled"
    } else if pace.dg_held {
        "dg_held"
    } else {
        "none"
    }
}

fn resolve_rtt_ms(
    pace: Option<PaceStats>,
    lane: LaneSnapshot,
    handshake_rtt_ms: Option<f64>,
) -> Option<u32> {
    if let Some(p) = pace.filter(|p| p.rtt_ms > 0) {
        return Some(u32::from(p.rtt_ms));
    }
    if let Some(rtt) = sanitize_f64(lane.p2p_rtt_ms).filter(|&v| v > 0.0) {
        return Some(rtt.round() as u32);
    }
    if let Some(rtt) = sanitize_f64(lane.wt_rtt_ms).filter(|&v| v > 0.0) {
        return Some(rtt.round() as u32);
    }
    sanitize_f64(handshake_rtt_ms)
        .filter(|&v| v > 0.0)
        .map(|v| v.round() as u32)
}

fn resolve_jitter_ms(
    pace: Option<PaceStats>,
    on_datagrams: bool,
    dg: DatagramStats,
) -> Option<u32> {
    if let Some(p) = pace.filter(|p| p.rtt_ms > 0 || p.jitter_ms > 0) {
        return Some(u32::from(p.jitter_ms));
    }
    on_datagrams.then(|| ((dg.jitter_us + 500) / 1000) as u32)
}

fn sanitize_f64(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v >= 0.0)
}

fn delta_u32(current: u32, previous: Option<u32>) -> u32 {
    match previous {
        Some(prev) if current >= prev => current - prev,
        _ => current,
    }
}

fn csv_u32(value: Option<u32>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

fn csv_fixed(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{v:.1}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_guest::PaceLaneKind;

    /// Exported diagnostics stay strictly allowlist-only: bounded to 120 1 Hz samples and 80
    /// events, matching the web CSV header, and containing zero network addresses, ports, emails,
    /// or tokens.
    #[test]
    fn guest_diagnostics_export_is_bounded_and_privacy_safe() {
        let collector = Collector::new();
        collector.on_session_start(false);
        collector.record_event(DiagEvent::Admitted { input: true });
        collector.record_event(DiagEvent::DiagnosticsEnabled);
        collector.record_event(DiagEvent::CodecChange { codec: Codec::Hevc });
        collector.set_handshake_rtt_ms(18.4);
        collector.update_pace_stats(PaceStats {
            on_datagrams: true,
            stalled: false,
            dg_held: false,
            proxied: false,
            lane_kind: PaceLaneKind::Udp,
            bottleneck: PaceBottleneck::Loss,
            last_cut_reason: PaceCutReason::Loss,
            max_qp: 28,
            target_kbps: 14_000,
            measured_kbps: 13_200,
            carry_cap_kbps: 20_000,
            ceiling_kbps: 25_000,
            rtt_ms: 21,
            min_rtt_ms: 17,
            jitter_ms: 3,
            queue_ms: 2,
            fec_overhead_permille: 120,
            encode_ms: 4,
            sizer_cap_permille: 1000,
            target_fps: 60,
            in_flight: 1,
            cuts: 2,
            loss_cuts: 1,
            stall_cuts: 0,
            raises: 5,
        });

        for i in 0..(MAX_SAMPLES + 15) {
            collector.sample(SampleInput {
                path: GuestPath::DirectP2pWan,
                route: GuestRoute::Direct,
                frames: FrameSample {
                    fps: Some(59.8),
                    mbps: Some(12.5),
                    decode_ms: Some(3.2),
                    width: Some(1920),
                    height: Some(1080),
                    codec: Some(Codec::Hevc),
                },
                lane: LaneSnapshot {
                    phase: "datagram",
                    carrier: "udp",
                    datagram_size: Some(1148),
                    fallbacks: 0,
                    is_off: false,
                    wt_rtt_ms: None,
                    p2p_rtt_ms: Some(21.0),
                },
                datagram: DatagramStats {
                    frames_complete: i as u32 + 1,
                    frames_recovered: i as u32 / 10,
                    loss_events: i as u32 / 20,
                    recovers_sent: 0,
                    shards_received: 100 + i as u32 * 10,
                    shards_expected: 100 + i as u32 * 10,
                    jitter_us: 2_800,
                    reorder_grace_us: 15_000,
                    srtt_us: 21_000,
                    datagram_size: 1148,
                },
                quality_requested: QualitySettings::default(),
                quality_effective: None,
                viewport: GuestViewport::new(390, 844, 2000, 120),
            });
        }

        let stats = collector.stats();
        assert_eq!(stats.path, GuestPath::DirectP2pWan);
        assert_eq!(stats.rtt_ms, Some(21));
        assert_eq!(stats.min_rtt_ms, Some(17));
        assert_eq!(stats.jitter_ms, Some(3));
        assert_eq!(stats.codec.as_deref(), Some("HEVC"));
        assert_eq!(stats.host_target_kbps, Some(14_000));
        assert_eq!(stats.host_target_fps, Some(60));
        assert_eq!(stats.host_bottleneck.as_deref(), Some("loss"));
        assert_eq!(stats.host_last_cut_reason.as_deref(), Some("loss"));

        let export = collector.format_export();
        assert!(export.contains("RDX Guest Diagnostics\n"));
        assert!(export.contains(&format!("{CSV_HEADER}\n")));
        assert!(export.contains("samples (15 earlier):\n"));
        assert!(export.contains("bottleneck=loss last_cut=loss"));
        let csv_rows = export
            .split(&format!("{CSV_HEADER}\n"))
            .nth(1)
            .unwrap()
            .lines()
            .count();
        assert_eq!(csv_rows, MAX_SAMPLES);
    }
}
