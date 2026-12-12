mod entity_patch;
mod pawn_state;
mod weapon_anim;

use crate::assets::{self, Reference14089};
use crate::codec::{self, Command, DecodeScratch, EntityClasses, Entry, Schema};
use crate::convert::Verify;
use crate::convert::bench::{StageTimings, Timer};
use crate::convert::common::{BaselinePair, get_or_init_once, patch_file_header, patch_server_info};
use crate::convert::field_ops;
use crate::convert::manifest;
use crate::convert::pipeline::{Stage, StageAction, StreamFrame};
use crate::convert::port_14089::entity_patch::{
	NativeExtras, OutputVerifier, RoundLifecycleTracker, patch_silenced_shot,
};
use crate::convert::port_14089::pawn_state::PawnVelocityTracker;
use crate::convert::port_14089::weapon_anim::WeaponAnimTracker;
use crate::convert::resource::{self, PawnAppearanceTracker};
use crate::convert::schema_map::{NamedSchema, SchemaMapper, SchemaRules};
use crate::convert::string_tables::{self, BaselineDecision, BaselineRewriter};
use crate::demo::packet::{self, field, msg};
use crate::demo::{NetMessage, cmd, netmsg, pb};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

pub(crate) const SOURCE_FIRST: i32 = 13948;
pub(crate) const SOURCE_LAST: i32 = 14088;
const TARGET_PATCH: u32 = 14089;

// Still declared in 14089's schema, but instantiating one crashes clients missing the old C4 panorama layout.
const REMOVED_CLASSES: &[&str] = &["CInfoOffscreenPanoramaTexture"];

// Top-level field renames between pre-14089 and 14089 schemas.
const FIELD_RENAMES: &[(&str, &str)] = &[("m_Entity_hLightProbeTexture", "m_Entity_hLightProbeTexture_AmbientCube")];

#[derive(Default, Debug)]
pub struct Report {
	pub frames: usize,
	pub entities_removed: u64,
	pub fields_copied: u64,
	pub fields_requantised: u64,
	pub fields_dropped: u64,
	pub models_remapped: u64,
	pub unknown_pawn_models: u64,
}

pub(crate) struct TargetBundle {
	reference: Reference14089,
	pub(crate) schema: Schema,
	pub(crate) named: NamedSchema,
	manifest_additions: Vec<String>,
	weapon_model_map: BTreeMap<u64, u64>,
}

impl TargetBundle {
	pub(crate) fn get() -> Result<&'static Self> {
		static TARGET: OnceLock<Result<TargetBundle, String>> = OnceLock::new();
		get_or_init_once(&TARGET, Self::load)
	}

	fn load() -> Result<Self> {
		let reference = assets::reference_14089()?;
		ensure!(
			reference.patch_version == TARGET_PATCH,
			"embedded 14089 reference has patch_version {}",
			reference.patch_version
		);
		let schema = Schema::from_frames(&reference.send_tables, &reference.class_info)?;
		let named = NamedSchema::from_schema(&schema)?;
		let manifest_additions = assets::manifest_14089()?;
		let weapon_model_map = assets::phase2_weapons_14089()?
			.into_iter()
			.map(|name| {
				(
					resource::resource_id(&format!("weapons/models/{name}.vmdl")),
					resource::resource_id(&format!("phase2/weapons/models/{name}_ag2.vmdl")),
				)
			})
			.collect();
		Ok(Self {
			reference,
			schema,
			named,
			manifest_additions,
			weapon_model_map,
		})
	}
}

pub(crate) struct Port14089<'a> {
	target: &'a TargetBundle,
	source_schema: &'a Schema,
	dropped_classes: HashSet<u32>,
	mapper: SchemaMapper<'a>,
	baselines: BaselineRewriter,
	baseline_cache: HashMap<BaselinePair, BaselinePair>,
	weapon_anim: WeaponAnimTracker<'a>,
	pawn_velocity: PawnVelocityTracker<'a>,
	pawn_appearance: PawnAppearanceTracker<'a>,
	native_extras: NativeExtras<'a>,
	round_lifecycle: RoundLifecycleTracker<'a>,
	output_verifier: OutputVerifier<'a>,
	verify: Verify,
	source_classes: EntityClasses,
	output_classes: EntityClasses,
	decode_scratch: DecodeScratch,
	server_tick: u32,
	headers_patched: usize,
	server_infos_patched: usize,
	send_tables_replaced: usize,
	class_infos_replaced: usize,
	report: Report,
}

impl<'a> Port14089<'a> {
	pub(crate) fn new(
		target: &'a TargetBundle,
		source_schema: &'a Schema,
		source_named: &'a NamedSchema,
		verify: Verify,
	) -> Result<Self> {
		let mapper = SchemaMapper::new(
			source_schema,
			&target.schema,
			source_named,
			&target.named,
			target.weapon_model_map.clone(),
			SchemaRules {
				top_level_copies: FIELD_RENAMES,
				..Default::default()
			},
		);
		let dropped_classes: HashSet<u32> = source_named
			.classes()
			.filter(|&(class_id, name)| mapper.map_class_opt(class_id).is_none() || REMOVED_CLASSES.contains(&name))
			.map(|(class_id, _)| class_id)
			.collect();

		let mesh_groups = resource::load_body_group_map(&assets::mesh_groups_14089()?)?;
		let pawn_appearance = PawnAppearanceTracker::new(&target.schema, &target.named, mesh_groups);

		Ok(Self {
			target,
			source_schema,
			dropped_classes,
			mapper,
			baselines: BaselineRewriter::default(),
			baseline_cache: HashMap::new(),
			weapon_anim: WeaponAnimTracker::new(source_schema, source_named, &target.named),
			pawn_velocity: PawnVelocityTracker::new(source_schema, source_named, &target.named)?,
			pawn_appearance,
			native_extras: NativeExtras::new(source_named, &target.named)?,
			round_lifecycle: RoundLifecycleTracker::new(source_named, &target.schema, &target.named)?,
			output_verifier: OutputVerifier::new(
				&target.schema,
				&target.named,
				REMOVED_CLASSES,
				target.weapon_model_map.clone(),
			),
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

	fn patch_file_header(&mut self, data: &[u8]) -> Result<Vec<u8>> {
		let patched = patch_file_header(data, TARGET_PATCH, self.target.reference.build_num, None)?;
		self.headers_patched += 1;
		Ok(patched)
	}

	fn patch_server_info(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
		self.server_infos_patched += 1;
		let patched = patch_server_info(payload, TARGET_PATCH, self.target.reference.max_classes)?;
		match pb::get_bytes(&patched, field::SERVER_INFO_GAME_SESSION_MANIFEST)? {
			Some(stored) => {
				let (updated, _) = manifest::append_missing(stored, &self.target.manifest_additions)?;
				Ok(pb::set_bytes(&patched, field::SERVER_INFO_GAME_SESSION_MANIFEST, &updated)?.0)
			}
			None => Ok(patched),
		}
	}

	fn convert_baseline_entry(
		&mut self,
		key: &[u8],
		data: &[u8],
		record_pawn_baseline: bool,
	) -> Result<BaselineDecision> {
		let (source_class, suffix) = string_tables::parse_baseline_key(key)?;
		if self.dropped_classes.contains(&source_class) {
			return Ok(BaselineDecision::Drop);
		}

		let cache_key = (key.to_vec(), data.to_vec());
		let (new_key, new_data) = if let Some(hit) = self.baseline_cache.get(&cache_key) {
			hit.clone()
		} else {
			let (source_fields, _) = codec::decode_fields(self.source_schema, source_class, data)?;
			let (target_class, mut target_fields) = self.mapper.map_fields(source_class, &source_fields)?;
			self.native_extras.apply_to_baseline(target_class, &mut target_fields);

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

			let formatted_key = match suffix {
				Some(s) => format!("{target_class}:{s}").into_bytes(),
				None => target_class.to_string().into_bytes(),
			};
			let pair = (formatted_key, encoded);
			self.baseline_cache.insert(cache_key, pair.clone());
			pair
		};

		if record_pawn_baseline && suffix.is_none() {
			let target_class: u32 = std::str::from_utf8(&new_key)?.parse()?;
			let (decoded, _) = codec::decode_fields(&self.target.schema, target_class, &new_data)?;
			self.pawn_appearance.record_baseline(target_class, &decoded)?;
		}

		Ok(BaselineDecision::Replace {
			key: new_key,
			data: new_data,
		})
	}

	fn rewrite_snapshot(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
		let mut baselines = std::mem::take(&mut self.baselines);
		let result = string_tables::rewrite_snapshot(bytes, Some(&mut baselines), false, &[], |k, v| {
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
		let is_full_packet = frame_cmd == cmd::FULL_PACKET;
		let t_dec = Timer::start();
		let mut data = frame.take_or_decompress()?;
		timings.add_decompress(t_dec);
		if is_full_packet && let Some(snapshot_bytes) = pb::get_bytes(&data, field::FULL_PACKET_STRING_TABLE)? {
			let patched = self.rewrite_snapshot(snapshot_bytes)?;
			data = pb::set_bytes(&data, field::FULL_PACKET_STRING_TABLE, &patched)?.0;
		}

		let t_split = Timer::start();
		let mut stream = netmsg::split(packet::stream(frame_cmd, &data)?)?;
		timings.add_packet_split(t_split);
		if let Some(tick_msg) = stream.messages.iter().find(|m| m.msg_type == msg::NET_TICK) {
			self.server_tick = pb::get_varint(&tick_msg.payload, field::NET_TICK_TICK)?.unwrap_or(0) as u32;
		}

		// Checkpoints decode against live entity state without mutating it.
		let mut live_source = if is_full_packet {
			self.source_classes.clone()
		} else {
			std::mem::take(&mut self.source_classes)
		};

		// Keep the wire path for checkpoints, multiple messages and legacy delete tails.
		let carry = frame_cmd == cmd::PACKET
			&& stream
				.messages
				.iter()
				.filter(|m| m.msg_type == msg::SVC_PACKET_ENTITIES)
				.count() == 1;
		let mut stream_changed = false;
		for message in &mut stream.messages {
			let replacement = match message.msg_type {
				msg::SVC_SERVER_INFO => Some(self.patch_server_info(&message.payload)?),
				msg::SVC_CLEAR_ALL_STRING_TABLES | msg::SVC_CREATE_STRING_TABLE | msg::SVC_UPDATE_STRING_TABLE => {
					let mut baselines = std::mem::take(&mut self.baselines);
					let result = baselines.rewrite_message(message, false, &[], |k, v| {
						self.convert_baseline_entry(k, v, !is_full_packet)
					});
					self.baselines = baselines;
					result?
				}
				msg::SVC_PACKET_ENTITIES => self.port_entity_message(
					message,
					is_full_packet,
					&mut live_source,
					carry.then_some(&mut frame.entities),
					timings,
				)?,
				_ => patch_silenced_shot(message)?,
			};
			if let Some(payload) = replacement {
				message.payload = payload.into();
				stream_changed = true;
			}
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
		is_full_packet: bool,
		live_source: &mut EntityClasses,
		carry: Option<&mut Option<codec::Decoded>>,
		timings: &mut StageTimings,
	) -> Result<Option<Vec<u8>>> {
		let before_classes = live_source.clone();
		let t_edec = Timer::start();
		let (decoded, _) = field_ops::decode_packet_entities_with_pvs_cached(
			self.source_schema,
			live_source,
			&message.payload,
			&mut self.decode_scratch,
		)?;
		timings.add_entity_decode(t_edec);

		let t_map = Timer::start();
		// 1. Drop entries belonging to classes removed in 14089 and strip deprecated 2-bit PVS flags (field 16)
		let kept: Vec<Entry> = decoded
			.entries
			.into_iter()
			.filter_map(|mut entry| {
				match &mut entry.command {
					Command::UpdateNoFields { .. } => return None,
					Command::Update { pvs_high_bit, .. } => *pvs_high_bit = None,
					_ => {}
				}
				let class_id = match entry.command {
					Command::Create { class_id, .. } => Some(class_id),
					_ => before_classes.get(entry.index),
				};
				if class_id.is_some_and(|c| self.dropped_classes.contains(&c)) {
					if matches!(entry.command, Command::Create { .. }) {
						self.report.entities_removed += 1;
					}
					return None;
				}
				Some(entry)
			})
			.collect();

		// 2. Observe source-schema signals for weapon animation state and pawn velocity.
		let restarted_weapons = if is_full_packet {
			Vec::new()
		} else {
			self.weapon_anim.observe_packet(&kept, live_source, self.server_tick)?
		};
		let moved_pawns = if is_full_packet {
			Vec::new()
		} else {
			self.pawn_velocity
				.observe_packet(&kept, live_source, self.server_tick)?
		};

		// 3. Map kept entity fields onto the 14089 schema and apply per-entity fixups in place.
		let mut converted = kept;
		for entry in &mut converted {
			match &mut entry.command {
				Command::Create { class_id, fields, .. } => {
					let new_class = self.mapper.map_fields_in_place(*class_id, fields)?;
					*class_id = new_class;
					self.pawn_appearance
						.apply_to_entity(entry.index, new_class, fields, true, is_full_packet)?;
					self.native_extras.apply_to_entity(new_class, fields);
					self.round_lifecycle
						.apply_to_entity(new_class, fields, true, is_full_packet)?;
				}
				Command::Update { fields, .. } => {
					let old_class = live_source
						.get(entry.index)
						.with_context(|| format!("update of unknown entity {}", entry.index))?;
					let new_class = self.mapper.map_fields_in_place(old_class, fields)?;
					self.pawn_appearance
						.apply_to_entity(entry.index, new_class, fields, false, is_full_packet)?;
					self.native_extras.apply_to_entity(new_class, fields);
					self.round_lifecycle
						.apply_to_entity(new_class, fields, false, is_full_packet)?;
				}
				_ => {}
			}
		}

		// 4. Inject synthesized weapon animation states and pawn velocities.
		self.weapon_anim
			.inject_states(&mut converted, &restarted_weapons, live_source, &self.mapper)?;
		if is_full_packet {
			self.pawn_velocity.inject_checkpoint_velocities(&mut converted);
		}
		self.pawn_velocity.inject_updates(&mut converted, &moved_pawns);

		// 5. Drop synthesized updates targeting entities currently outside PVS.
		if !is_full_packet {
			codec::drop_out_of_pvs_updates(&mut converted, &self.output_classes);
		}

		// 6. Validate output invariants against live target classes.
		let mut live_output = if is_full_packet {
			self.output_classes.clone()
		} else {
			std::mem::take(&mut self.output_classes)
		};
		live_output.follow(&converted)?;
		if self.verify == Verify::On {
			self.output_verifier.verify_entries(&converted, &live_output)?;
		}
		if !is_full_packet {
			self.output_classes = live_output;
		}
		timings.add_schema_map(t_map);

		// With a separate non-transmitted list, the only trailing bits are padding.
		// Final encoding regenerates that padding and the serialized-entity lengths.
		if let Some(slot) = carry
			&& pb::get_bytes(&message.payload, codec::entity::TAG_NON_TRANSMITTED_ENTITIES)?.is_some()
		{
			*slot = Some(codec::Decoded {
				entries: converted,
				field_bits: Vec::new(),
				tail: decoded.tail,
			});
			return if pb::get_varint(&message.payload, field::PACKET_ENTITIES_HAS_PVS_VIS_BITS)?.is_some() {
				Ok(Some(
					pb::set_varint(&message.payload, field::PACKET_ENTITIES_HAS_PVS_VIS_BITS, 0)?.0,
				))
			} else {
				Ok(None)
			};
		}

		// 7. Re-encode under the 14089 schema (with `Verify::On`, full decode-back runs post-write via `check_output`).
		let t_eenc = Timer::start();
		let (encoded, field_bits) = codec::encode_message_entities(
			&self.target.schema,
			&message.payload,
			&converted,
			false,
			None,
			&decoded.tail,
		)?;
		let serialized = codec::serialized_entities(&converted, &field_bits);
		let entry_count = converted.len();

		let mut edits = [
			pb::Edit::bytes(field::PACKET_ENTITIES_ENTITY_DATA, &encoded),
			pb::Edit::bytes(field::PACKET_ENTITIES_SERIALIZED_ENTITIES, &serialized),
			pb::Edit::varint(field::PACKET_ENTITIES_UPDATED_ENTRIES, entry_count as u64),
			pb::Edit::varint(field::PACKET_ENTITIES_HAS_PVS_VIS_BITS, 0),
		];
		let mut patched = pb::set_fields(&message.payload, &mut edits)?;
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
		timings.add_entity_encode(t_eenc);
		Ok(Some(patched))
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
		self.report.fields_copied = self.mapper.stats.fields_copied;
		self.report.fields_requantised = self.mapper.stats.fields_requantised;
		self.report.fields_dropped = self.mapper.stats.fields_dropped;
		self.report.models_remapped = self.mapper.stats.resources_remapped;
		self.report.unknown_pawn_models = self.pawn_appearance.unknown_model_count();
		Ok(self.report)
	}
}

impl Stage for Port14089<'_> {
	fn process(&mut self, frame: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<StageAction> {
		self.report.frames += 1;
		match frame.cmd() {
			cmd::ANIMATION_HEADER | cmd::ANIMATION_DATA => Ok(StageAction::Drop),
			cmd::FILE_HEADER => Ok(StageAction::Replace(self.patch_file_header(frame.data()?)?)),
			cmd::SEND_TABLES => {
				self.send_tables_replaced += 1;
				Ok(StageAction::Replace(self.target.reference.send_tables.clone()))
			}
			cmd::CLASS_INFO => {
				self.class_infos_replaced += 1;
				Ok(StageAction::Replace(self.target.reference.class_info.clone()))
			}
			cmd::STRING_TABLES => Ok(StageAction::Replace(self.rewrite_snapshot(frame.data()?)?)),
			cmd::PACKET | cmd::SIGNON_PACKET | cmd::FULL_PACKET => {
				Ok(StageAction::Replace(self.port_packet_frame(frame, timings)?))
			}
			_ => Ok(StageAction::Pass),
		}
	}
}
