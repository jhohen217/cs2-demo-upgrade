#![cfg(not(target_arch = "wasm32"))]

use super::ag2_symbols::FiredParticle;
use super::effects;
use super::port::{Port14155, TargetBundle, encode_packet_entities_msg, manifest_field_for};
use super::recipe::RecipeScratch;
use super::tracker::{Ag2Tracker, ApplyCtx, MAX_DT_SECS, MIN_DT_SECS, PawnPaths, PawnState};
use super::weapons::{TICK_RATE_HZ, WeaponPaths, WeaponState, weapon_paths_for};
use crate::codec::{self, Bits, Command, EntityClasses, Entry, FieldValue};
use crate::convert::bench::{StageTimings, Timer};
use crate::convert::field_ops;
use crate::convert::pipeline::{Stage, StageAction, StreamFrame};
use crate::convert::pool::WorkerPool;
use crate::demo::packet::{self, field, msg};
use crate::demo::{DemoWriter, Frame, Stream, cmd, netmsg, pb};
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::io::{Seek, Write};
use std::sync::mpsc::SyncSender;

const WINDOW_TICKS: usize = 64;

#[derive(Default)]
pub(crate) struct WriterTimings {
	pub(crate) stage: StageTimings,
	#[cfg(feature = "bench-timings")]
	pub(crate) compress_ns: u64,
}

impl WriterTimings {
	#[inline(always)]
	#[allow(unused_variables)]
	fn add_encode(&mut self, other: &EncodeTimings) {
		self.stage.add_assign(&other.stage);
		#[cfg(feature = "bench-timings")]
		{
			self.compress_ns += other.compress_ns;
		}
	}
}

#[derive(Default)]
struct EncodeTimings {
	stage: StageTimings,
	#[cfg(feature = "bench-timings")]
	compress_ns: u64,
}

pub(crate) enum WriterItem<'src> {
	Copy(&'src Frame<'src>),
	WriteRaw {
		source: &'src Frame<'src>,
		payload: Vec<u8>,
		#[cfg(feature = "bench-timings")]
		compress_ns: u64,
	},
	WriteUncompressed {
		source: &'src Frame<'src>,
		payload: Vec<u8>,
	},
	EncodeBatch {
		order: Vec<PendingFrame<'src>>,
		sources: Vec<&'src Frame<'src>>,
		jobs: Vec<EncodeJob>,
	},
}

pub(crate) fn run_writer_batch<W: Write + Seek>(
	item: WriterItem<'_>,
	writer: &mut DemoWriter<W>,
	encode_pool: &WorkerPool,
	target: &'static TargetBundle,
	timings: &mut WriterTimings,
) -> Result<()> {
	match item {
		WriterItem::Copy(source) => writer.copy(source),
		WriterItem::WriteRaw {
			source,
			payload,
			#[cfg(feature = "bench-timings")]
			compress_ns,
		} => {
			#[cfg(feature = "bench-timings")]
			{
				timings.compress_ns += compress_ns;
			}
			writer.write_raw_payload(Some(source), source.cmd, source.compressed, source.tick, &payload)
		}
		WriterItem::WriteUncompressed { source, payload } => {
			writer.write(Some(source), source.cmd, source.compressed, source.tick, &payload)
		}
		WriterItem::EncodeBatch { order, sources, jobs } => {
			let encoded = encode_pool.map(jobs, move |job| encode_and_compress(job, target));
			let mut payloads = Vec::with_capacity(encoded.len());
			for res in encoded {
				let (payload, enc_timings) = res?;
				timings.add_encode(&enc_timings);
				payloads.push(payload);
			}
			for entry in order {
				match entry {
					PendingFrame::PassThrough(source) => writer.copy(source)?,
					PendingFrame::Steady(idx) => {
						let source = sources[idx];
						writer.write_raw_payload(
							Some(source),
							source.cmd,
							source.compressed,
							source.tick,
							&payloads[idx],
						)?;
					}
				}
			}
			Ok(())
		}
	}
}

thread_local! {
	static SNAPPY_ENCODER: RefCell<(snap::raw::Encoder, Vec<u8>)> =
		RefCell::new((snap::raw::Encoder::new(), Vec::new()));
}

#[derive(Clone, Copy)]
struct TickMeta {
	server_tick: u32,
	dt: f32,
	cam_ticks: u32,
}

struct SteadyPacket<'a> {
	source: &'a Frame<'a>,
	data: Vec<u8>,
	stream: Stream,
	entity_msg_idx: usize,
	converted: Vec<Entry>,
	tail: Bits,
	has_pvs: bool,
	pawn_fields: Vec<(i32, Vec<FieldValue>)>,
	wpn_fields: Vec<(i32, Vec<FieldValue>)>,
}

pub(crate) enum PendingFrame<'a> {
	PassThrough(&'a Frame<'a>),
	Steady(usize),
}

struct PawnWindowJob {
	pawn_idx: i32,
	pawn: PawnState,
	active_wpn: Option<(i32, WeaponState, WeaponPaths)>,
	pawn_updates: Vec<Option<Vec<FieldValue>>>,
	wpn_updates: Vec<Option<Vec<FieldValue>>>,
}

struct PawnTickResult {
	fields: Vec<FieldValue>,
	recipe_emitted: bool,
	particles: Vec<FiredParticle>,
	mag_drop: Option<i32>,
}

struct PawnWindowOutput {
	pawn_idx: i32,
	pawn: PawnState,
	active_wpn: Option<(i32, WeaponState)>,
	ticks: Vec<PawnTickResult>,
	timings: StageTimings,
}

pub(crate) struct EncodeJob {
	frame_cmd: u32,
	compressed: bool,
	data: Vec<u8>,
	stream: Stream,
	entity_msg_idx: usize,
	converted: Vec<Entry>,
	tail: Bits,
	has_pvs: bool,
}

/// Checks if a packet is steady-state (no pawn/weapon structural changes or ownership changes)
/// and returns the list of weapons exclusively owned by living in-PVS pawns.
fn check_steady_state(
	tracker: &mut Ag2Tracker,
	target: &TargetBundle,
	classes: &EntityClasses,
	entries: &[Entry],
) -> Result<Option<Vec<i32>>> {
	if tracker.pawns.is_empty() {
		return Ok(None);
	}

	let pawn_class = tracker.pawn_paths.pawn_class;
	let life_path = tracker.pawn_paths.life_state;
	let active_wpn_path = tracker.pawn_paths.active_weapon;

	let mut parallel_weapons: Vec<i32> = Vec::with_capacity(tracker.pawns.len());
	for (&pawn_idx, pawn) in &tracker.pawns {
		if classes.is_out_of_pvs(pawn_idx) {
			continue;
		}
		if pawn.life_state != 0 {
			if pawn.slots.has_live() || pawn.sent_cam != Some(pawn.cam_values()) || pawn.sent_sec_handle.is_some() {
				return Ok(None);
			}
			continue;
		}
		if pawn.sent_sec_handle != pawn.active_weapon_handle {
			return Ok(None);
		}
		if let Some(wi) = pawn.active_weapon_entity {
			if parallel_weapons.contains(&wi) {
				return Ok(None);
			}
			if tracker.weapons.contains_key(&wi) {
				parallel_weapons.push(wi);
			}
		}
	}

	for (&w_idx, wpn) in &tracker.weapons {
		if classes.is_out_of_pvs(w_idx) {
			continue;
		}
		let expected_alg = if wpn.is_active { 6 } else { 2 };
		let expected_master = i32::from(wpn.is_active);
		if wpn.sent_alg != Some(expected_alg)
			|| wpn.sent_master != Some(expected_master)
			|| (wpn.is_active && wpn.sent_deploy_tick != wpn.deploy_tick)
		{
			return Ok(None);
		}
	}

	for entry in entries {
		let idx = entry.index;
		match &entry.command {
			Command::Create { class_id, .. } => {
				if *class_id == pawn_class
					|| tracker.pawns.contains_key(&idx)
					|| tracker.weapons.contains_key(&idx)
					|| weapon_paths_for(&mut tracker.weapon_paths, &target.schema, &target.named, *class_id)?.is_some()
				{
					return Ok(None);
				}
			}
			Command::Update { fields, .. } => {
				let Some(class_id) = classes.get(idx) else {
					continue;
				};
				if class_id == pawn_class {
					if fields.iter().any(|f| f.path == life_path || f.path == active_wpn_path) {
						return Ok(None);
					}
				} else if tracker.weapons.contains_key(&idx) {
					let _ = weapon_paths_for(&mut tracker.weapon_paths, &target.schema, &target.named, class_id)?;
				}
			}
			Command::Leave | Command::Delete => {
				if tracker.pawns.contains_key(&idx) || tracker.weapons.contains_key(&idx) {
					return Ok(None);
				}
			}
			Command::UpdateNoFields { .. } => {}
		}
	}

	Ok(Some(parallel_weapons))
}

fn run_pawn_window(
	mut job: PawnWindowJob,
	target: &'static TargetBundle,
	tick_meta: &[TickMeta],
	pawn_paths: PawnPaths,
) -> Result<PawnWindowOutput> {
	let schema = &target.schema;
	let bundle = &target.ag2;
	let syms = &target.ag2_syms;
	let mut scratch = RecipeScratch::default();
	let mut timings = StageTimings::default();
	let mut ticks = Vec::with_capacity(tick_meta.len());

	for (k, &meta) in tick_meta.iter().enumerate() {
		if let Some((_, ref mut wpn, _)) = job.active_wpn {
			wpn.advance_timers(meta.dt, syms);
		}
		job.pawn.advance_timers(meta.dt, syms);

		if let Some(ref p_fields) = job.pawn_updates[k] {
			job.pawn.decode_fields(schema, &pawn_paths, p_fields, false)?;
		}
		if let Some((_, ref mut wpn, ref wp)) = job.active_wpn
			&& let Some(ref w_fields) = job.wpn_updates[k]
		{
			wpn.decode_fields(schema, wp, w_fields, false, syms)?;
		}

		let planting = job.active_wpn.as_ref().is_some_and(|(_, w, _)| w.started_arming);
		job.pawn.step_camera(meta.cam_ticks, planting);

		let mut pawn_out = Vec::new();
		job.pawn.emit_cam_delta(&pawn_paths, false, &mut pawn_out);

		let wpn_mut = job.active_wpn.as_mut().map(|(_, w, _)| w);
		let (recipe_emitted, particles, mag_drop) = job.pawn.step_alive_ag2(
			wpn_mut,
			&pawn_paths,
			bundle,
			syms,
			meta.server_tick,
			meta.dt,
			false,
			&mut scratch,
			&mut pawn_out,
			&mut timings,
		)?;

		ticks.push(PawnTickResult {
			fields: pawn_out,
			recipe_emitted,
			particles,
			mag_drop,
		});
	}

	Ok(PawnWindowOutput {
		pawn_idx: job.pawn_idx,
		pawn: job.pawn,
		active_wpn: job.active_wpn.map(|(idx, w, _)| (idx, w)),
		ticks,
		timings,
	})
}

fn encode_and_compress(mut job: EncodeJob, target: &'static TargetBundle) -> Result<(Vec<u8>, EncodeTimings)> {
	let mut enc_timings = EncodeTimings::default();
	let t_eenc = Timer::start();
	let patched = encode_packet_entities_msg(
		&target.schema,
		&job.stream.messages[job.entity_msg_idx].payload,
		&job.converted,
		job.has_pvs,
		&job.tail,
	)?;
	enc_timings.stage.add_entity_encode(t_eenc);

	let t_join = Timer::start();
	job.stream.messages[job.entity_msg_idx].payload = patched.into();
	let joined = netmsg::join(&job.stream);
	let frame_data = packet::with_stream(job.frame_cmd, &job.data, &joined)?;
	enc_timings.stage.add_packet_join(t_join);

	let payload = if job.compressed {
		#[cfg(feature = "bench-timings")]
		let t_comp = Timer::start();
		let compressed = SNAPPY_ENCODER.with(|cell| {
			let mut borrow = cell.borrow_mut();
			let (enc, buf) = &mut *borrow;
			let max_len = snap::raw::max_compress_len(frame_data.len());
			if buf.len() < max_len {
				buf.resize(max_len, 0);
			}
			let n = enc
				.compress(&frame_data, &mut buf[..max_len])
				.context("snappy compress")?;
			Ok::<Vec<u8>, anyhow::Error>(buf[..n].to_vec())
		})?;
		#[cfg(feature = "bench-timings")]
		{
			enc_timings.compress_ns += t_comp.elapsed_ns();
		}
		compressed
	} else {
		frame_data
	};
	Ok((payload, enc_timings))
}

pub(crate) struct Windowed14155<'a, 'src> {
	port: Port14155<'a>,
	pending_order: Vec<PendingFrame<'src>>,
	steady_packets: Vec<SteadyPacket<'src>>,
	tick_meta: Vec<TickMeta>,
}

impl<'a, 'src> Windowed14155<'a, 'src> {
	pub(crate) fn new(port: Port14155<'a>) -> Self {
		Self {
			port,
			pending_order: Vec::with_capacity(WINDOW_TICKS * 2),
			steady_packets: Vec::with_capacity(WINDOW_TICKS),
			tick_meta: Vec::with_capacity(WINDOW_TICKS),
		}
	}

	pub(crate) fn finish(self) -> Result<super::port::Report> {
		self.port.finish()
	}

	pub(crate) fn process_frame(
		&mut self,
		sf: &mut StreamFrame<'src>,
		pool: &WorkerPool,
		writer_tx: &SyncSender<WriterItem<'src>>,
		timings: &mut StageTimings,
	) -> Result<()> {
		let frame_cmd = sf.cmd();
		if matches!(frame_cmd, cmd::ANIMATION_HEADER | cmd::ANIMATION_DATA) {
			self.port.report.frames += 1;
			return Ok(());
		}

		// Pure pass-through frames preserve exact order without flushing the active window.
		if !matches!(
			frame_cmd,
			cmd::FILE_HEADER
				| cmd::SEND_TABLES
				| cmd::CLASS_INFO
				| cmd::STRING_TABLES
				| cmd::SPAWN_GROUPS
				| cmd::PACKET
				| cmd::SIGNON_PACKET
				| cmd::FULL_PACKET
		) {
			self.port.report.frames += 1;
			if self.steady_packets.is_empty() {
				send_writer(writer_tx, WriterItem::Copy(sf.source))?;
			} else {
				self.pending_order.push(PendingFrame::PassThrough(sf.source));
			}
			return Ok(());
		}

		if frame_cmd != cmd::PACKET
			|| self
				.port
				.last_sign_on_create
				.is_some_and(|(signon_frame, _)| signon_frame == sf.index())
		{
			self.flush(pool, writer_tx, timings)?;
			return self.run_sequential(sf, writer_tx, timings);
		}

		let t_stage = Timer::start();
		let t_dec = Timer::start();
		let data = sf.take_or_decompress()?;
		timings.add_decompress(t_dec);

		let t_split = Timer::start();
		let stream = netmsg::split(packet::stream(frame_cmd, &data)?)?;
		timings.add_packet_split(t_split);

		// Check for control, string-table, manifest, or multi-entity messages.
		let mut entity_msg_idx = None;
		let mut is_control_barrier = false;
		for (i, message) in stream.messages.iter().enumerate() {
			match message.msg_type {
				msg::SVC_PACKET_ENTITIES => {
					if entity_msg_idx.is_some() {
						is_control_barrier = true;
					} else {
						entity_msg_idx = Some(i);
					}
				}
				msg::SVC_SERVER_INFO
				| msg::SVC_CLEAR_ALL_STRING_TABLES
				| msg::SVC_CREATE_STRING_TABLE
				| msg::SVC_UPDATE_STRING_TABLE
				| msg::GE_SOURCE1_LEGACY_GAME_EVENT_LIST => {
					is_control_barrier = true;
				}
				other if manifest_field_for(other).is_some() => {
					is_control_barrier = true;
				}
				_ => {}
			}
		}

		let Some(entity_idx) = entity_msg_idx.filter(|_| !is_control_barrier) else {
			timings.add_total(t_stage);
			sf.restore_data(data);
			self.flush(pool, writer_tx, timings)?;
			return self.run_sequential(sf, writer_tx, timings);
		};

		// Observe game events before SVC_PACKET_ENTITIES in stream order; trailing events queue for next tick.
		for message in &stream.messages[..entity_idx] {
			if message.msg_type == msg::GE_SOURCE1_LEGACY_GAME_EVENT
				&& let Some(hurt) = self.port.game_events.observe(message)?
			{
				self.port.pending_hurt.push(hurt);
			}
		}

		let next_tick = match stream.messages.iter().find(|m| m.msg_type == msg::NET_TICK) {
			Some(tick_msg) => pb::get_varint(&tick_msg.payload, field::NET_TICK_TICK)?.unwrap_or(0) as u32,
			None => self.port.server_tick,
		};

		let mut live_source = std::mem::take(&mut self.port.source_classes);
		let before_classes = self.port.has_dropped_classes.then(|| live_source.clone());
		let t_edec = Timer::start();
		let (decoded, has_pvs) = field_ops::decode_packet_entities_with_pvs_cached(
			self.port.source_schema,
			&mut live_source,
			&stream.messages[entity_idx].payload,
			&mut self.port.decode_scratch,
		)?;
		timings.add_entity_decode(t_edec);

		let t_map = Timer::start();
		let mut converted =
			self.port
				.map_packet_entries(decoded.entries, &live_source, before_classes.as_ref(), false)?;
		timings.add_schema_map(t_map);

		let parallel_weapons = if self.port.pending_hurt.is_empty() {
			check_steady_state(
				&mut self.port.ag2_tracker,
				self.port.target,
				&self.port.output_classes,
				&converted,
			)?
		} else {
			None
		};

		let Some(parallel_weapons) = parallel_weapons else {
			timings.add_total(t_stage);
			self.port.source_classes = live_source;
			self.flush(pool, writer_tx, timings)?;

			let t_barrier = Timer::start();
			self.port.report.frames += 1;
			self.port.server_tick = next_tick;
			let mut live_output = std::mem::take(&mut self.port.output_classes);
			let hurt_events = std::mem::take(&mut self.port.pending_hurt);
			for message in &stream.messages[entity_idx + 1..] {
				if message.msg_type == msg::GE_SOURCE1_LEGACY_GAME_EVENT
					&& let Some(hurt) = self.port.game_events.observe(message)?
				{
					self.port.pending_hurt.push(hurt);
				}
			}
			let mut extra_msgs = Vec::new();
			let mut ag2_ctx = ApplyCtx {
				schema: &self.port.target.schema,
				named: &self.port.target.named,
				bundle: &self.port.target.ag2,
				syms: &self.port.target.ag2_syms,
				classes: &live_output,
				hurt_events: &hurt_events,
				has_pvs,
				is_full_packet: false,
				server_tick: self.port.server_tick,
				effects: &mut self.port.effects,
				extra_msgs: &mut extra_msgs,
				report: &mut self.port.report,
				timings,
			};
			self.port.ag2_tracker.apply(&mut ag2_ctx, &mut converted)?;
			codec::drop_out_of_pvs_updates(&mut converted, &live_output);
			live_output.follow(&converted)?;
			self.port.output_classes = live_output;

			let mut stream = stream;
			let spliced = !extra_msgs.is_empty();
			if spliced {
				effects::splice_before_net_tick(&mut stream.messages, extra_msgs);
			}
			let entity_msg_idx = if spliced {
				stream
					.messages
					.iter()
					.position(|m| m.msg_type == msg::SVC_PACKET_ENTITIES)
					.unwrap()
			} else {
				entity_idx
			};
			let (payload, enc_timings) = encode_and_compress(
				EncodeJob {
					frame_cmd,
					compressed: sf.source.compressed,
					data,
					stream,
					entity_msg_idx,
					converted,
					tail: decoded.tail,
					has_pvs,
				},
				self.port.target,
			)?;
			timings.add_assign(&enc_timings.stage);
			timings.add_total(t_barrier);
			send_writer(
				writer_tx,
				WriterItem::WriteRaw {
					source: sf.source,
					payload,
					#[cfg(feature = "bench-timings")]
					compress_ns: enc_timings.compress_ns,
				},
			)?;
			return Ok(());
		};

		// Steady-state packet: advance non-parallel pawns/weapons on main thread; queue parallel pawns/weapons.
		self.port.report.frames += 1;
		self.port.server_tick = next_tick;
		self.port.source_classes = live_source;

		let tracker = &mut self.port.ag2_tracker;
		let dt = if tracker.prev_tick == 0 {
			MIN_DT_SECS
		} else {
			(next_tick.saturating_sub(tracker.prev_tick) as f32 / TICK_RATE_HZ).clamp(MIN_DT_SECS, MAX_DT_SECS)
		};
		tracker.prev_tick = next_tick;
		let cam_ticks = tracker
			.cam_last_tick
			.map_or(1, |t| next_tick.saturating_sub(t).clamp(1, 64));
		tracker.cam_last_tick = Some(next_tick);

		let pawn_paths = tracker.pawn_paths;
		let pawn_class = pawn_paths.pawn_class;
		let syms = &self.port.target.ag2_syms;
		let schema = &self.port.target.schema;
		let named = &self.port.target.named;

		for (&w_idx, wpn) in &mut tracker.weapons {
			if !parallel_weapons.contains(&w_idx) {
				wpn.advance_timers(dt, syms);
			}
		}
		for (&p_idx, pawn) in &mut tracker.pawns {
			if pawn.life_state != 0 || self.port.output_classes.is_out_of_pvs(p_idx) {
				pawn.advance_timers(dt, syms);
			}
		}

		let mut pawn_fields = Vec::new();
		let mut wpn_fields = Vec::new();
		for entry in &mut converted {
			let idx = entry.index;
			if let Command::Update { fields, .. } = &mut entry.command {
				let Some(class_id) = self.port.output_classes.get(idx) else {
					continue;
				};
				if class_id == pawn_class {
					if let Some(pawn) = tracker.pawns.get_mut(&idx) {
						if pawn.life_state == 0 && !self.port.output_classes.is_out_of_pvs(idx) {
							pawn_fields.push((idx, fields.clone()));
						} else {
							pawn.decode_fields(schema, &pawn_paths, fields, false)?;
						}
					}
				} else if let Some(wp) = weapon_paths_for(&mut tracker.weapon_paths, schema, named, class_id)? {
					fields.retain(|f| {
						f.path != wp.h_sequence && f.path != wp.seq_start_time && Some(f.path) != wp.anim_time
					});
					if let Some(wpn) = tracker.weapons.get_mut(&idx) {
						if parallel_weapons.contains(&idx) {
							wpn_fields.push((idx, fields.clone()));
						} else {
							wpn.decode_fields(schema, wp, fields, false, syms)?;
						}
					}
				}
			}
		}

		for (&p_idx, pawn) in &mut tracker.pawns {
			if pawn.life_state != 0 || self.port.output_classes.is_out_of_pvs(p_idx) {
				let planting = pawn
					.active_weapon_entity
					.and_then(|w| tracker.weapons.get(&w))
					.is_some_and(|w| w.started_arming);
				pawn.step_camera(cam_ticks, planting);
			}
		}

		for message in &stream.messages[entity_idx + 1..] {
			if message.msg_type == msg::GE_SOURCE1_LEGACY_GAME_EVENT
				&& let Some(hurt) = self.port.game_events.observe(message)?
			{
				self.port.pending_hurt.push(hurt);
			}
		}

		codec::drop_out_of_pvs_updates(&mut converted, &self.port.output_classes);
		self.port.output_classes.follow(&converted)?;

		let pkt_slot = self.steady_packets.len();
		self.steady_packets.push(SteadyPacket {
			source: sf.source,
			data,
			stream,
			entity_msg_idx: entity_idx,
			converted,
			tail: decoded.tail,
			has_pvs,
			pawn_fields,
			wpn_fields,
		});
		self.tick_meta.push(TickMeta {
			server_tick: next_tick,
			dt,
			cam_ticks,
		});
		self.pending_order.push(PendingFrame::Steady(pkt_slot));
		timings.add_total(t_stage);

		if self.steady_packets.len() >= WINDOW_TICKS {
			self.flush(pool, writer_tx, timings)?;
		}
		Ok(())
	}

	fn run_sequential(
		&mut self,
		sf: &mut StreamFrame<'src>,
		writer_tx: &SyncSender<WriterItem<'src>>,
		timings: &mut StageTimings,
	) -> Result<()> {
		let t = Timer::start();
		let action = self.port.process(sf, timings)?;
		timings.add_total(t);
		match action {
			StageAction::Pass => send_writer(writer_tx, WriterItem::Copy(sf.source))?,
			StageAction::Replace(payload) => send_writer(
				writer_tx,
				WriterItem::WriteUncompressed {
					source: sf.source,
					payload,
				},
			)?,
			StageAction::Drop => {}
		}
		Ok(())
	}

	pub(crate) fn flush(
		&mut self,
		pool: &WorkerPool,
		writer_tx: &SyncSender<WriterItem<'src>>,
		timings: &mut StageTimings,
	) -> Result<()> {
		if self.steady_packets.is_empty() {
			return Ok(());
		}

		let t_stage = Timer::start();
		let num_ticks = self.steady_packets.len();
		let tracker = &mut self.port.ag2_tracker;
		let target = self.port.target;
		let pawn_paths = tracker.pawn_paths;

		// Pass 1: Evaluate all living in-PVS pawns across the window in parallel.
		let active_pawn_ids: Vec<i32> = tracker
			.pawns
			.iter()
			.filter(|&(&idx, p)| p.life_state == 0 && !self.port.output_classes.is_out_of_pvs(idx))
			.map(|(&idx, _)| idx)
			.collect();

		let mut jobs = Vec::with_capacity(active_pawn_ids.len());
		for pawn_idx in active_pawn_ids {
			let pawn = tracker.pawns.remove(&pawn_idx).unwrap();
			let active_wpn = pawn.active_weapon_entity.and_then(|wi| {
				let wpn = tracker.weapons.remove(&wi)?;
				let wp = tracker.weapon_paths[wpn.class_id as usize]
					.as_ref()
					.and_then(Option::as_ref)
					.cloned()?;
				Some((wi, wpn, wp))
			});
			let active_wpn_idx = active_wpn.as_ref().map(|(wi, _, _)| *wi);

			let mut pawn_updates = Vec::with_capacity(num_ticks);
			let mut wpn_updates = Vec::with_capacity(num_ticks);
			for pkt in &mut self.steady_packets {
				let p_upd = pkt
					.pawn_fields
					.iter_mut()
					.find(|(id, _)| *id == pawn_idx)
					.map(|(_, f)| std::mem::take(f));
				pawn_updates.push(p_upd);
				let w_upd = active_wpn_idx.and_then(|wi| {
					pkt.wpn_fields
						.iter_mut()
						.find(|(id, _)| *id == wi)
						.map(|(_, f)| std::mem::take(f))
				});
				wpn_updates.push(w_upd);
			}

			jobs.push(PawnWindowJob {
				pawn_idx,
				pawn,
				active_wpn,
				pawn_updates,
				wpn_updates,
			});
		}

		let tick_meta = std::sync::Arc::new(std::mem::take(&mut self.tick_meta));
		let pawn_results = pool.map(jobs, move |job| run_pawn_window(job, target, &tick_meta, pawn_paths));

		let mut outputs = Vec::with_capacity(pawn_results.len());
		for res in pawn_results {
			let out = res?;
			timings.add_assign(&out.timings);
			tracker.pawns.insert(out.pawn_idx, out.pawn);
			if let Some((wi, wpn)) = out.active_wpn {
				tracker.weapons.insert(wi, wpn);
			}
			outputs.push((out.pawn_idx, out.ticks));
		}

		// Merge pawn fields and emit particle/mag-drop effects in exact deterministic `(tick, pawn_idx)` order.
		let mut sources = Vec::with_capacity(num_ticks);
		let mut encode_jobs = Vec::with_capacity(num_ticks);
		for (k, mut pkt) in self.steady_packets.drain(..).enumerate() {
			let mut extra_msgs = Vec::new();
			for (pawn_idx, pawn_ticks) in &mut outputs {
				let tick_res = &mut pawn_ticks[k];
				if tick_res.recipe_emitted {
					self.port.report.recipes_emitted += 1;
				}
				if !tick_res.fields.is_empty() {
					let fields = std::mem::take(&mut tick_res.fields);
					field_ops::merge_entity_fields(&mut pkt.converted, *pawn_idx, pkt.has_pvs, fields);
				}
				if let Some(weapon_handle) = tracker.pawns.get(pawn_idx).and_then(|p| p.active_weapon_handle) {
					for ev in &tick_res.particles {
						if self
							.port
							.effects
							.emit_particle(ev, &target.ag2, weapon_handle, &mut extra_msgs)?
						{
							self.port.report.particles_emitted += 1;
						}
					}
				}
				if let Some(bone_token) = tick_res.mag_drop {
					self.port.effects.emit_mag_drop(*pawn_idx, bone_token, &mut extra_msgs);
					self.port.report.mag_drops_emitted += 1;
				}
			}
			let mut entity_msg_idx = pkt.entity_msg_idx;
			if !extra_msgs.is_empty() {
				effects::splice_before_net_tick(&mut pkt.stream.messages, extra_msgs);
				entity_msg_idx = pkt
					.stream
					.messages
					.iter()
					.position(|m| m.msg_type == msg::SVC_PACKET_ENTITIES)
					.unwrap();
			}
			sources.push(pkt.source);
			encode_jobs.push(EncodeJob {
				frame_cmd: pkt.source.cmd,
				compressed: pkt.source.compressed,
				data: pkt.data,
				stream: pkt.stream,
				entity_msg_idx,
				converted: pkt.converted,
				tail: pkt.tail,
				has_pvs: pkt.has_pvs,
			});
		}

		let order = std::mem::take(&mut self.pending_order);
		timings.add_total(t_stage);

		// Hand off Pass 2 (parallel encode + Snappy compress + ordered write) to the background writer stage.
		send_writer(
			writer_tx,
			WriterItem::EncodeBatch {
				order,
				sources,
				jobs: encode_jobs,
			},
		)?;
		Ok(())
	}
}

fn send_writer<'src>(tx: &SyncSender<WriterItem<'src>>, item: WriterItem<'src>) -> Result<()> {
	tx.send(item)
		.map_err(|_| anyhow::anyhow!("writer worker terminated early"))
}
