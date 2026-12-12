use super::effects::{self, EffectEmitter, GameEventTracker, PlayerHurtEvent};
use super::tracker::Ag2Tracker;
use super::{SCHEMA_RULES, TARGET_PATCH};
use crate::assets::{self, Remap14155};
use crate::codec::{self, Bits, Command, DecodeScratch, EntityClasses, Entry, FieldValue, Path, Schema, Value};
use crate::convert::Verify;
use crate::convert::bench::{StageTimings, Timer};
use crate::convert::common::{
	BaselinePair, find_server_start_tick, get_or_init_once, patch_file_header, patch_server_info,
};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::manifest::{self, Edit};
use crate::convert::pipeline::{Stage, StageAction, StreamFrame};
use crate::convert::resource::{self, PawnAppearanceTracker};
use crate::convert::schema_map::{NamedSchema, PAWN_CLASS_NAME, SchemaMapper};
use crate::convert::string_tables::{
	self, ANIM_ASSET_DATA_TABLE, ANIM_TASK_TYPES_TABLE, BaselineDecision, BaselineRewriter, ReferenceTable,
};
use crate::demo::packet::{self, field, msg};
use crate::demo::{Demo, NetMessage, cmd, netmsg, pb};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

pub(super) const MOVED_MODEL_PREFIX: &str = "characters/models/";
// `CUtlStringToken` (MurmurHash2, seed 0x31415926) of "weapon_center": attachment 14155 parents owned weapons to.
const WEAPON_CENTER_TOKEN: u32 = 973_653_956;
const NATIVE_ANIM_TIMING_LEN: u64 = 24;
// 14141 -> 14155 player-model bone map for `m_nForceBone`/`m_nRagdollDamageBone` (from agent `m_modelSkeleton`).
// 14155 puts `root_motion` at 0 (shifting pelvis..head_0 from 0..6 to 1..7) and drops `weapon_hand_*`
// (mapped to `hand_*`) and `chesthier_offset`/`weaponhier_*` (mapped to `spine_2` = 4).
const HIT_BONES_14155: [i32; 28] = [
	1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 11, 12, 13, 14, 15, 15, 16, 4, 4, 4, 4, 17, 18, 19, 20, 21, 22,
];

pub(super) fn manifest_field_for(msg_type: u32) -> Option<u32> {
	match msg_type {
		msg::SVC_SERVER_INFO => Some(field::SERVER_INFO_GAME_SESSION_MANIFEST),
		msg::NET_SPAWN_GROUP_LOAD => Some(field::SPAWN_GROUP_LOAD_MANIFEST),
		msg::NET_SPAWN_GROUP_MANIFEST_UPDATE => Some(field::SPAWN_GROUP_MANIFEST_UPDATE_MANIFEST),
		_ => None,
	}
}

#[derive(Default, Debug)]
pub struct Report {
	pub frames: usize,
	pub entities_removed: u64,
	pub fields_copied: u64,
	pub fields_requantised: u64,
	pub fields_dropped: u64,
	pub resources_remapped: u64,
	pub unknown_pawn_models: u64,
	pub hit_bones_unmapped: u64,
	pub recipes_emitted: u64,
	pub particles_emitted: u64,
	pub mag_drops_emitted: u64,
	pub flinches_triggered: u64,
}

pub(crate) struct TargetBundle {
	pub(super) build_num: u32,
	pub(super) max_classes: u32,
	pub(super) send_tables: Vec<u8>,
	pub(super) class_info: Vec<u8>,
	pub(super) schema: Schema,
	pub(super) named: NamedSchema,
	pub(super) anim_task_types: ReferenceTable,
	pub(super) anim_asset_data: ReferenceTable,
	pub(super) pawn_static_ag2: Vec<FieldValue>,
	baseline_defaults: HashMap<u32, Vec<FieldValue>>,
	pub(super) remap: Remap14155,
	pub(super) ag2: crate::assets::ag2::Ag2Bundle,
	pub(super) ag2_syms: super::ag2_symbols::Ag2Symbols,
}

fn build_anim_asset_data(
	def: &assets::AnimAssetDataDef,
	mut weapon_skeletons: Vec<(String, Vec<String>)>,
) -> Result<ReferenceTable> {
	weapon_skeletons.sort_by(|a, b| a.0.cmp(&b.0));

	let mut entries = Vec::with_capacity(2 + weapon_skeletons.len());

	let mut graph_payload = Vec::new();
	graph_payload.extend_from_slice(&def.worldmodel_graph_version.to_le_bytes());
	graph_payload.extend_from_slice(&u32::try_from(def.worldmodel_graph_resources.len())?.to_le_bytes());
	for res in &def.worldmodel_graph_resources {
		graph_payload.extend_from_slice(res.as_bytes());
		graph_payload.push(0);
	}
	entries.push((def.worldmodel_graph_key.clone(), graph_payload));
	entries.push((def.character_skeleton_key.clone(), def.character_skeleton_data.clone()));

	for (key, bones) in weapon_skeletons {
		let mut payload = Vec::new();
		payload.extend_from_slice(&1u32.to_le_bytes());
		payload.extend_from_slice(&u32::try_from(bones.len())?.to_le_bytes());
		for bone in bones {
			payload.extend_from_slice(bone.as_bytes());
			payload.push(0);
		}
		payload.extend_from_slice(&0u32.to_le_bytes());
		entries.push((key, payload));
	}

	ReferenceTable::build(
		ANIM_ASSET_DATA_TABLE.to_string(),
		&def.format,
		def.data_compressed,
		entries,
	)
}

impl TargetBundle {
	pub(crate) fn get() -> Result<&'static Self> {
		static TARGET: OnceLock<Result<TargetBundle, String>> = OnceLock::new();
		get_or_init_once(&TARGET, Self::load)
	}

	fn load() -> Result<Self> {
		let target = assets::target_14155()?;
		ensure!(
			target.patch_version == TARGET_PATCH,
			"embedded 14155 target has patch_version {}",
			target.patch_version
		);
		let weapon_skeletons = assets::weapon_skeletons_14155()?;
		let ag2 = assets::ag2_bundle_14155()?;
		#[cfg(debug_assertions)]
		ag2.validate()?;
		let ag2_syms =
			super::ag2_symbols::Ag2Symbols::from_bundle(&ag2, &target.anim_asset_data.worldmodel_graph_resources)?;
		let schema = Schema::from_frames(&target.send_tables, &target.class_info)?;
		let named = NamedSchema::from_schema(&schema)?;
		let anim_task_types = ReferenceTable::build(
			ANIM_TASK_TYPES_TABLE.to_string(),
			&target.anim_task_types.format,
			target.anim_task_types.data_compressed,
			target.anim_task_types.entries,
		)?;
		let anim_asset_data = build_anim_asset_data(&target.anim_asset_data, weapon_skeletons)?;
		let mut baseline_defaults = HashMap::with_capacity(target.baseline_defaults.len());
		for (class_name, fields) in target.baseline_defaults {
			let class_id = named
				.class_id(&class_name)
				.with_context(|| format!("14155 target schema lacks baseline default class {class_name}"))?;
			baseline_defaults.insert(class_id, fields);
		}
		let remap = assets::remap_14155()?;
		Ok(Self {
			build_num: target.build_num,
			max_classes: target.max_classes,
			send_tables: target.send_tables,
			class_info: target.class_info,
			schema,
			named,
			anim_task_types,
			anim_asset_data,
			pawn_static_ag2: target.pawn_static_ag2,
			baseline_defaults,
			remap,
			ag2,
			ag2_syms,
		})
	}
}

struct PawnPaths {
	pawn: u32,
	processed: Vec<Path>,
	anim_timing: Path,
	hit_bones: [Path; 2],
}

impl PawnPaths {
	fn resolve(schema: &Schema, named: &NamedSchema) -> Result<Self> {
		let pawn = named
			.class_id(PAWN_CLASS_NAME)
			.context("14155 target schema lacks CCSPlayerPawn")?;
		let req = |parts: &[&str]| {
			named
				.find_path(pawn, parts)
				.with_context(|| format!("14155 target schema lacks {PAWN_CLASS_NAME}.{}", parts.join(".")))
		};
		let mut processed = vec![req(&["m_pMovementServices", "m_bHasEverProcessedCommand"])?];
		processed.extend(named.find_path(pawn, &["m_pChoreoComponent"]));
		for path in &processed {
			field_ops::check_fixed(schema, pawn, path, &Bits::bit(true), Value::Bool(true))?;
		}
		let anim_timing = req(&["m_pWeaponServices", "m_networkAnimTiming"])?;
		let hit_bones = [req(&["m_nForceBone"])?, req(&["m_nRagdollDamageBone"])?];
		for path in &hit_bones {
			field_ops::check_fixed(schema, pawn, path, &Bits::zigzag(-7), Value::I32(-7))?;
		}
		Ok(Self {
			pawn,
			processed,
			anim_timing,
			hit_bones,
		})
	}
}

fn find_last_sign_on_create(src: &Demo<'_>) -> Result<Option<(usize, usize)>> {
	let mut last = None;
	for frame in src.frames.iter().filter(|f| f.cmd == cmd::SIGNON_PACKET) {
		let stream = packet::messages(frame)?;
		for (msg_idx, message) in stream.messages.iter().enumerate() {
			if message.msg_type == msg::SVC_CREATE_STRING_TABLE {
				last = Some((frame.index, msg_idx));
			}
		}
	}
	Ok(last)
}

pub(crate) struct Port14155<'a> {
	pub(super) target: &'static TargetBundle,
	pub(super) source_schema: &'a Schema,
	pub(super) mapper: SchemaMapper<'a>,
	baselines: BaselineRewriter,
	baseline_cache: HashMap<BaselinePair, BaselinePair>,
	pub(super) pawn_appearance: PawnAppearanceTracker<'static>,
	pawn_paths: PawnPaths,
	pub(super) ag2_tracker: Ag2Tracker,
	pub(super) has_dropped_classes: bool,
	pub(super) game_events: GameEventTracker,
	pub(super) effects: EffectEmitter,
	pub(super) pending_hurt: Vec<PlayerHurtEvent>,
	#[allow(clippy::option_option)]
	weapon_attach_paths: Vec<Option<Option<(Path, Path)>>>,
	pub(super) last_sign_on_create: Option<(usize, usize)>,
	server_start_tick_backfill: Option<i32>,
	verify: Verify,
	pub(super) source_classes: EntityClasses,
	pub(super) output_classes: EntityClasses,
	pub(super) decode_scratch: DecodeScratch,
	pub(super) server_tick: u32,
	headers_patched: usize,
	server_infos_patched: usize,
	send_tables_replaced: usize,
	class_infos_replaced: usize,
	pub(super) report: Report,
}

impl<'a> Port14155<'a> {
	pub(crate) fn new(
		target: &'static TargetBundle,
		source_schema: &'a Schema,
		source_named: &'a NamedSchema,
		src: &Demo<'_>,
		verify: Verify,
	) -> Result<Self> {
		let mapper = SchemaMapper::new(
			source_schema,
			&target.schema,
			source_named,
			&target.named,
			target.remap.id_map.clone(),
			SCHEMA_RULES,
		);
		let mesh_groups = resource::load_body_group_map(&assets::mesh_groups_14155()?)?;
		let pawn_appearance = PawnAppearanceTracker::new(&target.schema, &target.named, mesh_groups);
		let pawn_paths = PawnPaths::resolve(&target.schema, &target.named)?;
		let ag2_tracker = Ag2Tracker::new(&target.schema, &target.named, crate::demo::patch_version(src)?)?;
		let has_dropped_classes = (0..source_schema.classes.len() as u32).any(|c| mapper.map_class_opt(c).is_none());
		let last_sign_on_create = find_last_sign_on_create(src)?;
		let server_start_tick_backfill = find_server_start_tick(src)?;

		Ok(Self {
			target,
			source_schema,
			mapper,
			baselines: BaselineRewriter::default(),
			baseline_cache: HashMap::new(),
			pawn_appearance,
			pawn_paths,
			ag2_tracker,
			has_dropped_classes,
			game_events: GameEventTracker::default(),
			effects: EffectEmitter::default(),
			pending_hurt: Vec::new(),
			weapon_attach_paths: vec![None; target.schema.classes.len()],
			last_sign_on_create,
			server_start_tick_backfill,
			verify,
			source_classes: EntityClasses::default(),
			output_classes: EntityClasses::default(),
			decode_scratch: DecodeScratch::default(),
			server_tick: 0,
			headers_patched: 0,
			server_infos_patched: 0,
			send_tables_replaced: 0,
			class_infos_replaced: 0,
			report: Report::default(),
		})
	}

	fn rewrite_manifest(&mut self, stored: &[u8]) -> Result<Option<Vec<u8>>> {
		if self.target.remap.path_map.is_empty() {
			return Ok(None);
		}
		let path_map = &self.target.remap.path_map;
		let known_ids = &self.target.remap.known_ids;
		let rewritten = manifest::rewrite(stored, |p| {
			let id = resource::resource_id(p.strip_suffix("_c").unwrap_or(p));
			if let Some(new_path) = path_map.get(&id) {
				Edit::Rename(new_path.clone())
			} else if p.starts_with(MOVED_MODEL_PREFIX) && !known_ids.contains(&id) {
				Edit::Drop
			} else {
				Edit::Keep
			}
		})?;
		Ok(rewritten.map(|(bytes, _)| bytes))
	}

	fn rewrite_manifest_field(&mut self, msg: &[u8], number: u32) -> Result<Option<Vec<u8>>> {
		let Some(stored) = pb::get_bytes(msg, number)? else {
			return Ok(None);
		};
		let Some(rewritten) = self.rewrite_manifest(stored)? else {
			return Ok(None);
		};
		Ok(Some(pb::set_bytes(msg, number, &rewritten)?.0))
	}

	fn rewrite_spawn_groups(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>> {
		let mut changed = false;
		let mut out = Vec::with_capacity(data.len());
		for fl in pb::fields(data) {
			let fl = fl?;
			let rewritten = match (fl.number, fl.bytes()) {
				(field::SPAWN_GROUPS_MSGS, Some(entry_bytes)) => {
					let mut stream = netmsg::split(entry_bytes)?;
					let mut entry_changed = false;
					for message in &mut stream.messages {
						if let Some(tag) = manifest_field_for(message.msg_type)
							&& let Some(payload) = self.rewrite_manifest_field(&message.payload, tag)?
						{
							message.payload = payload.into();
							entry_changed = true;
						}
					}
					entry_changed.then(|| netmsg::join(&stream))
				}
				_ => None,
			};
			match rewritten {
				Some(bytes) => {
					changed = true;
					pb::write_bytes_field(&mut out, fl.number, &bytes);
				}
				None => out.extend_from_slice(fl.raw),
			}
		}
		Ok(changed.then_some(out))
	}

	fn patch_file_header(&mut self, data: &[u8]) -> Result<Vec<u8>> {
		let patched = patch_file_header(
			data,
			TARGET_PATCH,
			self.target.build_num,
			self.server_start_tick_backfill,
		)?;
		self.headers_patched += 1;
		Ok(patched)
	}

	fn patch_server_info(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
		self.server_infos_patched += 1;
		let patched = patch_server_info(payload, TARGET_PATCH, self.target.max_classes)?;
		Ok(self
			.rewrite_manifest_field(&patched, field::SERVER_INFO_GAME_SESSION_MANIFEST)?
			.unwrap_or(patched))
	}

	pub(super) fn apply_pawn_static_ag2(&self, class_id: u32, fields: &mut Vec<FieldValue>) {
		if class_id == self.pawn_paths.pawn {
			FieldEditor::new(fields).upsert_all(self.target.pawn_static_ag2.iter().cloned());
		}
	}

	pub(super) fn mark_processed(&self, class_id: u32, fields: &mut Vec<FieldValue>) {
		if class_id != self.pawn_paths.pawn {
			return;
		}
		FieldEditor::new(fields).upsert_all(self.pawn_paths.processed.iter().map(|&path| FieldValue {
			path,
			value: Bits::bit(true),
		}));
	}

	pub(super) fn trim_anim_timing(&self, class_id: u32, fields: &mut Vec<FieldValue>) -> Result<()> {
		if class_id != self.pawn_paths.pawn {
			return Ok(());
		}
		let path = self.pawn_paths.anim_timing;
		let prefix = path.as_slice();
		let len = prefix.len();
		fields.retain(|f| {
			let s = f.path.as_slice();
			!(s.len() == len + 1 && &s[..len] == prefix && s[len] as u64 >= NATIVE_ANIM_TIMING_LEN)
		});
		if let Some(f) = fields.iter_mut().find(|f| f.path == path) {
			let n = u64::from(field_ops::decode_u32(&self.target.schema, class_id, &path, &f.value)?);
			if n > NATIVE_ANIM_TIMING_LEN {
				f.value = Bits::varint(NATIVE_ANIM_TIMING_LEN);
			}
		}
		Ok(())
	}

	pub(super) fn renumber_hit_bones(&mut self, class_id: u32, fields: &mut [FieldValue]) -> Result<()> {
		if class_id != self.pawn_paths.pawn {
			return Ok(());
		}
		let paths = &self.pawn_paths.hit_bones;
		for f in fields.iter_mut().filter(|f| paths.contains(&f.path)) {
			let bone = field_ops::read_zigzag32(&f.value)?;
			match usize::try_from(bone).ok().and_then(|b| HIT_BONES_14155.get(b)) {
				Some(&new_bone) => f.value = Bits::zigzag(new_bone),
				None if bone == -1 => {}
				None => self.report.hit_bones_unmapped += 1,
			}
		}
		Ok(())
	}

	fn weapon_attach_for(&mut self, class_id: u32) -> Result<Option<(Path, Path)>> {
		let idx = class_id as usize;
		if idx < self.weapon_attach_paths.len()
			&& let Some(cached) = self.weapon_attach_paths[idx]
		{
			return Ok(cached);
		}
		let named = &self.target.named;
		let is_weapon = super::is_weapon_class(&self.target.schema, named, class_id);
		let found = match (
			is_weapon,
			named.find_path(class_id, &["CBodyComponent", "m_skeletonInstance/m_hParent"]),
			named.find_path(
				class_id,
				&["CBodyComponent", "m_skeletonInstance/m_hierarchyAttachName"],
			),
		) {
			(true, Some(parent), Some(attach)) => {
				let bits = Bits::varint(u64::from(WEAPON_CENTER_TOKEN));
				field_ops::check_fixed(
					&self.target.schema,
					class_id,
					&attach,
					&bits,
					Value::U32(WEAPON_CENTER_TOKEN),
				)?;
				Some((parent, attach))
			}
			_ => None,
		};
		if idx >= self.weapon_attach_paths.len() {
			self.weapon_attach_paths.resize(idx + 1, None);
		}
		self.weapon_attach_paths[idx] = Some(found);
		Ok(found)
	}

	pub(super) fn attach_weapon(&mut self, class_id: u32, fields: &mut Vec<FieldValue>) -> Result<()> {
		let Some((parent_path, attach_path)) = self.weapon_attach_for(class_id)? else {
			return Ok(());
		};
		let mut editor = FieldEditor::new(fields);
		let Some(handle) = editor.find(&parent_path).cloned() else {
			return Ok(());
		};
		let value = if field_ops::read_entity_handle_index(&handle).is_some() {
			Bits::varint(u64::from(WEAPON_CENTER_TOKEN))
		} else {
			Bits::byte(0)
		};
		editor.upsert(attach_path, value);
		Ok(())
	}

	fn convert_baseline_entry(
		&mut self,
		key: &[u8],
		data: &[u8],
		record_pawn_baseline: bool,
	) -> Result<BaselineDecision> {
		let (source_class, suffix) = string_tables::parse_baseline_key(key)?;
		let Some(target_class) = self.mapper.map_class_opt(source_class) else {
			return Ok(BaselineDecision::Drop);
		};
		let need_pawn_baseline =
			record_pawn_baseline && suffix.is_none() && self.pawn_appearance.is_pawn_class(target_class);
		let need_ag2_baseline = record_pawn_baseline
			&& suffix.is_none()
			&& self
				.ag2_tracker
				.wants_baseline(&self.target.schema, &self.target.named, target_class)?;

		let cache_key = (key.to_vec(), data.to_vec());
		let (new_key, new_data) = if let Some(hit) = self.baseline_cache.get(&cache_key) {
			let pair = hit.clone();
			if need_pawn_baseline || need_ag2_baseline {
				let (decoded, _) = codec::decode_fields(&self.target.schema, target_class, &pair.1)?;
				if need_pawn_baseline {
					self.pawn_appearance.record_baseline(target_class, &decoded)?;
				}
				if need_ag2_baseline {
					self.ag2_tracker.record_baseline(
						&self.target.schema,
						&self.target.named,
						target_class,
						&decoded,
					)?;
				}
			}
			pair
		} else {
			let (source_fields, _) = codec::decode_fields(self.source_schema, source_class, data)?;
			let (_, mut target_fields) = self.mapper.map_fields(source_class, &source_fields)?;
			self.renumber_hit_bones(target_class, &mut target_fields)?;

			if let Some(defaults) = self.target.baseline_defaults.get(&target_class) {
				let have: BTreeSet<Path> = target_fields.iter().map(|f| f.path).collect();
				let mut added = Vec::new();
				for d in defaults {
					if !have.contains(&d.path)
						&& self.mapper.is_new(target_class, &d.path)
						&& self
							.mapper
							.vector_container_prefix(target_class, &d.path)
							.is_none_or(|pref| {
								!target_fields
									.iter()
									.any(|f| f.path.as_slice().starts_with(pref.as_slice()))
							}) {
						added.push(d.clone());
					}
				}
				target_fields.extend(added);
				target_fields.sort_by_key(|a| a.path);
			}
			if let Some(h_seq) =
				self.ag2_tracker
					.weapon_h_sequence_path(&self.target.schema, &self.target.named, target_class)?
			{
				target_fields.retain(|f| f.path != h_seq);
			}

			let encoded = codec::encode_fields(&target_fields, None)?;
			if self.verify == Verify::On {
				let (roundtrip, _) = codec::decode_fields(&self.target.schema, target_class, &encoded)
					.context("decode ported baseline")?;
				ensure!(
					roundtrip == target_fields,
					"ported baseline for {} failed decode-back check",
					self.source_schema.class_name(source_class)
				);
			}
			if need_pawn_baseline {
				self.pawn_appearance.record_baseline(target_class, &target_fields)?;
			}
			if need_ag2_baseline {
				self.ag2_tracker.record_baseline(
					&self.target.schema,
					&self.target.named,
					target_class,
					&target_fields,
				)?;
			}

			let formatted_key = match suffix {
				Some(s) => format!("{target_class}:{s}").into_bytes(),
				None => target_class.to_string().into_bytes(),
			};
			let pair = (formatted_key, encoded);
			self.baseline_cache.insert(cache_key, pair.clone());
			pair
		};

		Ok(BaselineDecision::Replace {
			key: new_key,
			data: new_data,
		})
	}

	fn rewrite_snapshot(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
		let refs = [&self.target.anim_task_types, &self.target.anim_asset_data];
		let mut baselines = std::mem::take(&mut self.baselines);
		let result = string_tables::rewrite_snapshot(bytes, Some(&mut baselines), true, &refs, |k, v| {
			self.convert_baseline_entry(k, v, false)
		});
		self.baselines = baselines;
		result
	}

	fn port_packet_frame(&mut self, frame: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<Vec<u8>> {
		// A seek snapshot can itself be followed by sparse table updates inside
		// the same packet. Translate both with one private copy of the slot map.
		// Never let those updates replace the linear stream's table state.
		if frame.cmd() != cmd::FULL_PACKET {
			return self.rewrite_packet_frame(frame, timings);
		}
		let linear = self.baselines.clone();
		let result = self.rewrite_packet_frame(frame, timings);
		self.baselines = linear;
		result
	}

	fn rewrite_packet_frame(&mut self, frame: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<Vec<u8>> {
		let frame_cmd = frame.cmd();
		let frame_index = frame.index();
		let is_full_packet = frame_cmd == cmd::FULL_PACKET;
		let t_dec = Timer::start();
		let mut data = frame.take_or_decompress()?;
		timings.add_decompress(t_dec);
		if is_full_packet && let Some(snapshot_bytes) = pb::get_bytes(&data, field::FULL_PACKET_STRING_TABLE)? {
			let patched = self.rewrite_snapshot(snapshot_bytes)?;
			data = pb::set_bytes(&data, field::FULL_PACKET_STRING_TABLE, &patched)?.0;
		}

		let t_split = Timer::start();
		let mut stream = StreamFrame::packet_stream(frame.stream.take(), frame_cmd, &data)?;
		timings.add_packet_split(t_split);
		if !is_full_packet && let Some(tick_msg) = stream.messages.iter().find(|m| m.msg_type == msg::NET_TICK) {
			self.server_tick = pb::get_varint(&tick_msg.payload, field::NET_TICK_TICK)?.unwrap_or(0) as u32;
		}

		let mut live_source = if is_full_packet {
			self.source_classes.clone()
		} else {
			std::mem::take(&mut self.source_classes)
		};

		let mut stream_changed = false;
		let mut extra_msgs = Vec::new();
		for message in &mut stream.messages {
			let replacement = match message.msg_type {
				msg::SVC_SERVER_INFO => Some(self.patch_server_info(&message.payload)?),
				msg_type if manifest_field_for(msg_type).is_some() => {
					let tag = manifest_field_for(msg_type).unwrap();
					self.rewrite_manifest_field(&message.payload, tag)?
				}
				msg::SVC_CLEAR_ALL_STRING_TABLES | msg::SVC_CREATE_STRING_TABLE | msg::SVC_UPDATE_STRING_TABLE => {
					let refs = [&self.target.anim_task_types, &self.target.anim_asset_data];
					let mut baselines = std::mem::take(&mut self.baselines);
					let result = baselines.rewrite_message(message, true, &refs, |k, v| {
						self.convert_baseline_entry(k, v, !is_full_packet)
					});
					self.baselines = baselines;
					result?
				}
				msg::GE_SOURCE1_LEGACY_GAME_EVENT_LIST | msg::GE_SOURCE1_LEGACY_GAME_EVENT if !is_full_packet => {
					if let Some(hurt) = self.game_events.observe(message)? {
						self.pending_hurt.push(hurt);
					}
					None
				}
				msg::SVC_PACKET_ENTITIES => Some(self.port_entity_message(
					message,
					frame.entities.take(),
					is_full_packet,
					&mut live_source,
					&mut extra_msgs,
					timings,
				)?),
				_ => None,
			};
			if let Some(payload) = replacement {
				message.payload = payload.into();
				stream_changed = true;
			}
		}

		if let Some((signon_frame, after_idx)) = self.last_sign_on_create
			&& signon_frame == frame_index
		{
			let refs = [&self.target.anim_task_types, &self.target.anim_asset_data];
			if self
				.baselines
				.inject_missing_creates(&mut stream.messages, after_idx, &refs)?
			{
				stream_changed = true;
			}
		}

		if !is_full_packet && frame_cmd == cmd::PACKET && !extra_msgs.is_empty() {
			effects::splice_before_net_tick(&mut stream.messages, extra_msgs);
			stream_changed = true;
		}

		if !is_full_packet {
			self.source_classes = live_source;
		}
		if stream_changed {
			let t_join = Timer::start();
			data = packet::with_stream(frame_cmd, &data, &netmsg::join(&stream))?;
			timings.add_packet_join(t_join);
		}
		Ok(data)
	}

	fn port_entity_message(
		&mut self,
		message: &NetMessage,
		carried: Option<codec::Decoded>,
		is_full_packet: bool,
		live_source: &mut EntityClasses,
		extra_msgs: &mut Vec<NetMessage>,
		timings: &mut StageTimings,
	) -> Result<Vec<u8>> {
		let before_classes = self.has_dropped_classes.then(|| live_source.clone());
		let t_edec = Timer::start();
		let decoded = field_ops::take_or_decode_entities(
			carried,
			self.source_schema,
			live_source,
			&message.payload,
			&mut self.decode_scratch,
		)?;
		timings.add_entity_decode(t_edec);

		let t_map = Timer::start();
		let mut converted =
			self.map_packet_entries(decoded.entries, live_source, before_classes.as_ref(), is_full_packet)?;
		timings.add_schema_map(t_map);

		let mut live_output = if is_full_packet {
			self.output_classes.clone()
		} else {
			std::mem::take(&mut self.output_classes)
		};

		let hurt_events = if is_full_packet {
			Vec::new()
		} else {
			std::mem::take(&mut self.pending_hurt)
		};
		let mut ag2_ctx = super::tracker::ApplyCtx {
			schema: &self.target.schema,
			named: &self.target.named,
			bundle: &self.target.ag2,
			syms: &self.target.ag2_syms,
			classes: &live_output,
			hurt_events: &hurt_events,
			is_full_packet,
			server_tick: self.server_tick,
			effects: &mut self.effects,
			extra_msgs,
			report: &mut self.report,
			timings,
		};
		self.ag2_tracker.apply(&mut ag2_ctx, &mut converted)?;

		if !is_full_packet {
			codec::drop_out_of_pvs_updates(&mut converted, &live_output);
		}

		live_output.follow(&converted)?;
		if !is_full_packet {
			self.output_classes = live_output;
		}

		let t_eenc = Timer::start();
		let patched = encode_packet_entities_msg(&self.target.schema, &message.payload, &converted, &decoded.tail)?;
		timings.add_entity_encode(t_eenc);
		Ok(patched)
	}

	pub(super) fn map_packet_entries(
		&mut self,
		entries: Vec<Entry>,
		live_source: &EntityClasses,
		before_classes: Option<&EntityClasses>,
		is_full_packet: bool,
	) -> Result<Vec<Entry>> {
		let mut converted: Vec<Entry> = if let Some(before_classes) = before_classes {
			entries
				.into_iter()
				.filter(|entry| {
					let class_id = match entry.command {
						Command::Create { class_id, .. } => Some(class_id),
						_ => before_classes.get(entry.index),
					};
					let drop = class_id.is_some_and(|c| self.mapper.map_class_opt(c).is_none());
					if drop && matches!(entry.command, Command::Create { .. }) {
						self.report.entities_removed += 1;
					}
					!drop
				})
				.collect()
		} else {
			entries
		};

		for entry in &mut converted {
			match &mut entry.command {
				Command::Create { class_id, fields, .. } => {
					let new_class = self.mapper.map_fields_in_place(*class_id, fields)?;
					*class_id = new_class;
					self.pawn_appearance
						.apply_to_entity(entry.index, new_class, fields, true, is_full_packet)?;
					self.mark_processed(new_class, fields);
					self.apply_pawn_static_ag2(new_class, fields);
					self.trim_anim_timing(new_class, fields)?;
					self.renumber_hit_bones(new_class, fields)?;
					self.attach_weapon(new_class, fields)?;
				}
				Command::Update { fields, .. } => {
					let old_class = live_source
						.get(entry.index)
						.with_context(|| format!("update of unknown entity {}", entry.index))?;
					let new_class = self.mapper.map_fields_in_place(old_class, fields)?;
					self.pawn_appearance
						.apply_to_entity(entry.index, new_class, fields, false, is_full_packet)?;
					self.trim_anim_timing(new_class, fields)?;
					self.renumber_hit_bones(new_class, fields)?;
					self.attach_weapon(new_class, fields)?;
				}
				_ => {}
			}
		}
		Ok(converted)
	}

	pub(crate) fn finish(mut self) -> Result<Report> {
		ensure!(
			self.headers_patched == 1,
			"expected one DEM_FileHeader, patched {}",
			self.headers_patched
		);
		ensure!(self.server_infos_patched >= 1, "no svc_ServerInfo found to patch");
		ensure!(
			self.send_tables_replaced >= 1 && self.class_infos_replaced >= 1,
			"no DEM_SendTables and DEM_ClassInfo found to replace"
		);
		ensure!(
			self.baselines.has_table(ANIM_TASK_TYPES_TABLE),
			"no create for string table {ANIM_TASK_TYPES_TABLE}"
		);
		ensure!(
			self.baselines.has_table(ANIM_ASSET_DATA_TABLE),
			"no create for string table {ANIM_ASSET_DATA_TABLE}"
		);
		self.report.fields_copied = self.mapper.stats.fields_copied;
		self.report.fields_requantised = self.mapper.stats.fields_requantised;
		self.report.fields_dropped = self.mapper.stats.fields_dropped;
		self.report.resources_remapped = self.mapper.stats.resources_remapped;
		self.report.unknown_pawn_models = self.pawn_appearance.unknown_model_count();
		Ok(self.report)
	}
}

impl Stage for Port14155<'_> {
	fn process(&mut self, frame: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<StageAction> {
		self.report.frames += 1;
		match frame.cmd() {
			// 14141 (AG1) stored baked skeleton poses in DEM_AnimationHeader/DEM_AnimationData;
			// 14155 (AG2) replaces them with m_SerializePoseRecipeAG2* entity fields, so drop these frames.
			cmd::ANIMATION_HEADER | cmd::ANIMATION_DATA => Ok(StageAction::Drop),
			cmd::FILE_HEADER => Ok(StageAction::Replace(self.patch_file_header(frame.data()?)?)),
			cmd::SEND_TABLES => {
				self.send_tables_replaced += 1;
				Ok(StageAction::Replace(self.target.send_tables.clone()))
			}
			cmd::CLASS_INFO => {
				self.class_infos_replaced += 1;
				Ok(StageAction::Replace(self.target.class_info.clone()))
			}
			cmd::STRING_TABLES => Ok(StageAction::Replace(self.rewrite_snapshot(frame.data()?)?)),
			cmd::SPAWN_GROUPS => match self.rewrite_spawn_groups(frame.data()?)? {
				Some(bytes) => Ok(StageAction::Replace(bytes)),
				None => Ok(StageAction::Pass),
			},
			cmd::PACKET | cmd::SIGNON_PACKET | cmd::FULL_PACKET => {
				Ok(StageAction::Replace(self.port_packet_frame(frame, timings)?))
			}
			_ => Ok(StageAction::Pass),
		}
	}
}

pub(super) fn encode_packet_entities_msg(
	schema: &Schema,
	orig_payload: &[u8],
	converted: &[Entry],
	tail: &Bits,
) -> Result<Vec<u8>> {
	let (encoded, field_bits) = codec::encode_message_entities(schema, orig_payload, converted, false, None, tail)?;
	let serialized = codec::serialized_entities(converted, &field_bits);
	let entry_count = converted.len();

	let mut edits = [
		pb::Edit::bytes(field::PACKET_ENTITIES_ENTITY_DATA, &encoded),
		pb::Edit::bytes(field::PACKET_ENTITIES_SERIALIZED_ENTITIES, &serialized),
		pb::Edit::varint(field::PACKET_ENTITIES_UPDATED_ENTRIES, entry_count as u64),
	];
	let mut patched = pb::set_fields(orig_payload, &mut edits)?;
	ensure!(
		edits[0].replaced == 1,
		"svc_PacketEntities has {} entity_data fields",
		edits[0].replaced
	);
	ensure!(
		edits[1].replaced == 1,
		"svc_PacketEntities has {} serialized_entities fields",
		edits[1].replaced
	);
	if edits[2].replaced == 0 && entry_count > 0 {
		pb::write_varint_field(&mut patched, field::PACKET_ENTITIES_UPDATED_ENTRIES, entry_count as u64);
	}
	Ok(patched)
}
