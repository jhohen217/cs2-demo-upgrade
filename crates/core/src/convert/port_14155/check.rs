use super::TARGET_PATCH;
use super::port::{MOVED_MODEL_PREFIX, TargetBundle, manifest_field_for};
use super::recipe::{self, MAX_RECIPE_SLOTS, RecipePaths, TopoTask};
use crate::assets::Remap14155;
use crate::assets::ag2::WORLDMODEL_RESOURCE_COUNT;
use crate::codec::{self, Command, EntityClasses, FieldValue, Path, Schema};
use crate::convert::common::is_animation_frame;
use crate::convert::field_ops;
use crate::convert::manifest;
use crate::convert::resource;
use crate::convert::schema_map::{FastMap, NamedSchema, PAWN_CLASS_NAME};
use crate::convert::string_tables::{
	self, ANIM_ASSET_DATA_TABLE, ANIM_TASK_TYPES_TABLE, INSTANCE_BASELINE_TABLE, ReferenceTable, SeekTable,
	StringTableSnapshot, USERINFO_TABLE,
};
use crate::demo::packet::{self, field, msg};
use crate::demo::stringtable::{self, TableFormat};
use crate::demo::{self, Demo, cmd, netmsg, pb};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;

const MAX_DYNAMIC_BUFFER_BYTES: usize = 4096;
const MAX_TOPOLOGY_BYTES: usize = 1024;

#[derive(Default)]
struct PawnRecipeState {
	slots: BTreeMap<u8, Vec<TopoTask>>,
	active_slot: u8,
	dyn_buf: Vec<u8>,
}

impl PawnRecipeState {
	fn apply_and_validate(
		&mut self,
		schema: &Schema,
		pawn_class: u32,
		paths: &RecipePaths,
		fields: &[FieldValue],
	) -> Result<bool> {
		let mut touched = false;
		let slots_prefix = paths.slots.as_slice();
		let dyn_prefix = paths.dynamic.as_slice();

		for fv in fields {
			match fv.path.as_slice() {
				_ if fv.path == paths.slots => {
					let len = field_ops::decode_u32(schema, pawn_class, &fv.path, &fv.value)?;
					ensure!(
						len as usize <= MAX_RECIPE_SLOTS,
						"pose recipe slots length {len} exceeds {MAX_RECIPE_SLOTS}"
					);
					self.slots.retain(|&slot, _| u32::from(slot) < len);
					touched = true;
				}
				[a, b, slot_raw, 0] if [*a, *b] == *slots_prefix => {
					let slot = u8::try_from(*slot_raw)
						.ok()
						.filter(|&s| usize::from(s) < MAX_RECIPE_SLOTS)
						.with_context(|| format!("pose recipe slot index {slot_raw} out of range"))?;
					let mut reader = fv.value.reader();
					let len = reader.read_varint32()? as usize;
					ensure!(
						len <= MAX_TOPOLOGY_BYTES,
						"pose recipe topology length {len} exceeds {MAX_TOPOLOGY_BYTES}"
					);
					let topo_bytes = reader.read_bytes(len)?;
					ensure!(
						reader.bits_left() == 0,
						"pose recipe topology binary block has {} trailing bits",
						reader.bits_left()
					);
					let topo = recipe::decode_topology(&topo_bytes)
						.with_context(|| format!("invalid pose recipe topology in slot {slot}"))?;
					self.slots.insert(slot, topo);
					touched = true;
				}
				_ if fv.path == paths.active_slot => {
					let slot = field_ops::decode_u32(schema, pawn_class, &fv.path, &fv.value)?;
					ensure!(
						(slot as usize) < MAX_RECIPE_SLOTS,
						"pose recipe active slot {slot} out of range"
					);
					self.active_slot = slot as u8;
					touched = true;
				}
				_ if fv.path == paths.dynamic => {
					let len = field_ops::decode_u32(schema, pawn_class, &fv.path, &fv.value)? as usize;
					ensure!(
						len <= MAX_DYNAMIC_BUFFER_BYTES,
						"pose recipe dynamic buffer length {len} exceeds {MAX_DYNAMIC_BUFFER_BYTES}"
					);
					self.dyn_buf.resize(len, 0);
					touched = true;
				}
				[a, b, idx_raw] if [*a, *b] == *dyn_prefix => {
					let idx = usize::try_from(*idx_raw)
						.ok()
						.filter(|&i| i < MAX_DYNAMIC_BUFFER_BYTES)
						.with_context(|| format!("pose recipe dynamic byte index {idx_raw} out of range"))?;
					let val = field_ops::decode_u32(schema, pawn_class, &fv.path, &fv.value)?;
					ensure!(val <= 255, "pose recipe dynamic byte {val} exceeds u8");
					if idx >= self.dyn_buf.len() {
						self.dyn_buf.resize(idx + 1, 0);
					}
					self.dyn_buf[idx] = val as u8;
					touched = true;
				}
				_ => {}
			}
		}

		let mut validated_recipe = false;
		if touched && !self.dyn_buf.is_empty() {
			let topo = self
				.slots
				.get(&self.active_slot)
				.with_context(|| format!("pose recipe active slot {} has no topology", self.active_slot))?;
			recipe::decode_dynamic(topo, &self.dyn_buf, WORLDMODEL_RESOURCE_COUNT)?;
			validated_recipe = true;
		}
		Ok(validated_recipe)
	}
}

fn check_manifest_paths(paths: &[String], remap: &Remap14155) -> Result<()> {
	for path in paths {
		let id = resource::resource_id(path.strip_suffix("_c").unwrap_or(path));
		ensure!(
			!remap.path_map.contains_key(&id),
			"manifest still contains unmapped moved path {path}"
		);
		ensure!(
			!path.starts_with(MOVED_MODEL_PREFIX) || remap.known_ids.contains(&id),
			"manifest still contains dropped moved path {path}"
		);
	}
	Ok(())
}

fn check_manifest(stored: &[u8], remap: &Remap14155) -> Result<()> {
	check_manifest_paths(&manifest::list_files(stored)?, remap)
}

fn check_userinfo_bytes(value: &[u8]) -> Result<()> {
	ensure!(
		string_tables::rewrite_userinfo_value(value)?.is_none(),
		"userinfo entry still has legacy 0xFF00 userid"
	);
	Ok(())
}

fn weapon_h_seq_for(
	schema: &Schema,
	named: &NamedSchema,
	cache: &mut FastMap<u32, Option<Path>>,
	class_id: u32,
) -> Option<Path> {
	*cache.entry(class_id).or_insert_with(|| {
		super::is_weapon_class(schema, named, class_id)
			.then(|| named.find_path(class_id, &["CBodyComponent", "m_animationController/m_hSequence"]))
			.flatten()
	})
}

fn check_table_entries<'a>(
	schema: &Schema,
	named: &NamedSchema,
	weapon_h_seq: &mut FastMap<u32, Option<Path>>,
	table_name: &str,
	entries: impl ExactSizeIterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
	expected_tables: &[&ReferenceTable],
	source_label: &str,
) -> Result<()> {
	match table_name {
		INSTANCE_BASELINE_TABLE => {
			for (key, data) in entries {
				if let (Some(k), Some(v)) = (key, data) {
					string_tables::check_baseline_roundtrip(schema, k, v)?;
					let (class_id, _) = string_tables::parse_baseline_key(k)?;
					if let Some(h_seq) = weapon_h_seq_for(schema, named, weapon_h_seq, class_id) {
						let (fields, _) = codec::decode_fields(schema, class_id, v)?;
						ensure!(
							!fields.iter().any(|f| f.path == h_seq),
							"{source_label} {INSTANCE_BASELINE_TABLE}: weapon {} still contains m_animationController/m_hSequence",
							schema.class_name(class_id)
						);
					}
				}
			}
		}
		USERINFO_TABLE => {
			for (_, data) in entries {
				if let Some(v) = data {
					check_userinfo_bytes(v)?;
				}
			}
		}
		ANIM_TASK_TYPES_TABLE | ANIM_ASSET_DATA_TABLE => {
			if let Some(expected) = expected_tables.iter().find(|r| r.name == table_name) {
				ensure!(
					entries.len() == expected.items.len(),
					"{source_label} {table_name} has {} entries, expected {}",
					entries.len(),
					expected.items.len()
				);
				for ((key, data), (exp_key, exp_val)) in entries.zip(&expected.items) {
					let Some(k) = key else {
						bail!("{source_label} {table_name} entry missing key");
					};
					let actual_bytes = data.unwrap_or(&[]);
					ensure!(
						k == exp_key.as_bytes() && actual_bytes == exp_val.as_slice(),
						"{source_label} {table_name} entry mismatch for {exp_key}"
					);
				}
			}
		}
		_ => {}
	}
	Ok(())
}

fn check_snapshot(
	schema: &Schema,
	named: &NamedSchema,
	weapon_h_seq: &mut FastMap<u32, Option<Path>>,
	bytes: &[u8],
	expected_tables: &[&ReferenceTable],
) -> Result<StringTableSnapshot> {
	let snap = StringTableSnapshot::decode(bytes)?;
	let mut found = vec![false; expected_tables.len()];
	for table in &snap.tables {
		let Some(name) = table.name.as_deref() else {
			continue;
		};
		for (slot, ref_table) in expected_tables.iter().enumerate() {
			if name == ref_table.name {
				found[slot] = true;
			}
		}
		let items = table
			.items
			.iter()
			.map(|item| (item.key.as_deref().map(str::as_bytes), item.data.as_deref()));
		check_table_entries(schema, named, weapon_h_seq, name, items, expected_tables, "snapshot")?;
	}
	for (ref_table, was_found) in expected_tables.iter().zip(found) {
		ensure!(was_found, "snapshot lacks {}", ref_table.name);
	}
	Ok(snap)
}

fn check_table_stream(
	schema: &Schema,
	named: &NamedSchema,
	weapon_h_seq: &mut FastMap<u32, Option<Path>>,
	data: &[u8],
	count: i32,
	format: &TableFormat,
	expected_tables: &[&ReferenceTable],
) -> Result<()> {
	let update = stringtable::decode(data, count, format)?;
	let decoded_values: Vec<Option<std::borrow::Cow<'_, [u8]>>> = update
		.entries
		.iter()
		.map(|e| e.value.as_ref().map(|v| v.data()).transpose())
		.collect::<Result<_>>()?;
	let entries = update
		.entries
		.iter()
		.zip(&decoded_values)
		.map(|(entry, value)| (entry.key.as_ref().map(|k| k.full.as_slice()), value.as_deref()));
	check_table_entries(
		schema,
		named,
		weapon_h_seq,
		&format.name,
		entries,
		expected_tables,
		"stream",
	)
}

pub fn check_layout(src: &Demo<'_>, out: &Demo<'_>) -> Result<()> {
	let header = out
		.first(cmd::FILE_HEADER)
		.context("output has no DEM_FileHeader")?
		.data()?;
	let patch = pb::get_varint(&header, field::FILE_HEADER_PATCH_VERSION)?.map_or(0, pb::int32);
	ensure!(
		patch as u32 == TARGET_PATCH,
		"output header has patch version {}",
		demo::format_patch(patch)
	);

	let target = TargetBundle::get()?;
	let build_num = pb::get_varint(&header, field::FILE_HEADER_BUILD_NUM)?.unwrap_or(0) as u32;
	ensure!(
		build_num == target.build_num,
		"output header has build_num {build_num}, expected {}",
		target.build_num
	);

	let out_st = out.first(cmd::SEND_TABLES).context("output lacks DEM_SendTables")?;
	let out_ci = out.first(cmd::CLASS_INFO).context("output lacks DEM_ClassInfo")?;
	ensure!(
		out_st.data()?.as_ref() == target.send_tables.as_slice(),
		"output DEM_SendTables does not match embedded 14155 target"
	);
	ensure!(
		out_ci.data()?.as_ref() == target.class_info.as_slice(),
		"output DEM_ClassInfo does not match embedded 14155 target"
	);
	ensure!(
		!out.frames.iter().any(|f| is_animation_frame(f.cmd)),
		"output still contains animation frames"
	);

	let src_non_anim = src.frames.iter().filter(|f| !is_animation_frame(f.cmd));
	let mut out_iter = out.frames.iter();
	for src_frame in src_non_anim {
		let out_frame = out_iter.next().context("output ended early")?;
		ensure!(
			(src_frame.cmd, src_frame.tick) == (out_frame.cmd, out_frame.tick),
			"frame {} changed kind or tick",
			src_frame.index
		);
	}
	ensure!(out_iter.next().is_none(), "output has extra frames");

	Ok(())
}

/// Check the decoded payloads and the final header, schema and frame sequence.
pub fn check_output(src: &Demo<'_>, out: &Demo<'_>) -> Result<()> {
	check_layout(src, out)?;
	check_payloads(|visit| {
		for frame in &out.frames {
			visit(frame)?;
		}
		Ok(())
	})
}

/// Read the contiguous prefix written before the writer seeks back to patch the header.
/// A short final block can be the original opaque trailer. Check the exact frame count
/// and the finalized header separately after the writer has closed.
pub fn check_stream(mut input: impl std::io::Read) -> Result<usize> {
	use crate::demo::frame::{HEADER_LEN, read_frame};
	input.read_exact(&mut [0; HEADER_LEN])?;
	let mut count = 0;
	let mut buf = Vec::new();
	let mut block = vec![0u8; 256 * 1024];
	check_payloads(|visit| {
		loop {
			let n = input.read(&mut block)?;
			if n == 0 {
				break;
			}
			buf.extend_from_slice(&block[..n]);
			let mut offset = 0;
			while let Some((frame, end)) = read_frame(&buf, offset, count) {
				visit(&frame)?;
				count += 1;
				offset = end;
			}
			buf.drain(..offset);
		}
		Ok(())
	})?;
	Ok(count)
}

fn check_payloads(feed: impl FnOnce(&mut dyn FnMut(&demo::Frame<'_>) -> Result<()>) -> Result<()>) -> Result<()> {
	// check_layout requires an exact match of both schema frames with this target.
	let target = TargetBundle::get()?;
	let schema = &target.schema;
	let named = &target.named;
	let pawn_class_id = named
		.class_id(PAWN_CLASS_NAME)
		.context("output schema lacks CCSPlayerPawn")?;
	let recipe_paths = RecipePaths::resolve(named, pawn_class_id)?;
	let expected_tables = [&target.anim_task_types, &target.anim_asset_data];
	let mut is_model_field: FastMap<(u32, Path), bool> = FastMap::default();
	let mut weapon_h_seq: FastMap<u32, Option<Path>> = FastMap::default();
	let mut live_classes = EntityClasses::default();
	let mut scratch = codec::DecodeScratch::default();
	let mut live_recipes: BTreeMap<i32, PawnRecipeState> = BTreeMap::new();
	let mut tables: Vec<TableFormat> = Vec::new();
	let mut seek_table: Option<SeekTable> = None;
	let mut signon_anim_tasks_created = false;
	let mut signon_anim_assets_created = false;
	let mut any_pawn_created = false;
	let mut any_recipes_validated = false;

	feed(&mut |frame| {
		let ctx = || frame.describe();
		match frame.cmd {
			cmd::STRING_TABLES => {
				check_snapshot(schema, named, &mut weapon_h_seq, &frame.data()?, &expected_tables).with_context(ctx)?;
			}
			cmd::SPAWN_GROUPS => {
				let data = frame.data()?;
				for fl in pb::fields(&data) {
					let fl = fl?;
					if let (field::SPAWN_GROUPS_MSGS, Some(entry_bytes)) = (fl.number, fl.bytes()) {
						let stream = netmsg::split(entry_bytes).with_context(ctx)?;
						for message in &stream.messages {
							if let Some(tag) = manifest_field_for(message.msg_type)
								&& let Some(manifest_bytes) = pb::get_bytes(&message.payload, tag).with_context(ctx)?
							{
								check_manifest(manifest_bytes, &target.remap).with_context(ctx)?;
							}
						}
					}
				}
			}
			cmd::PACKET | cmd::SIGNON_PACKET | cmd::FULL_PACKET => {
				let is_full_packet = frame.cmd == cmd::FULL_PACKET;
				let data = frame.data()?;
				if is_full_packet && let Some(st_bytes) = pb::get_bytes(&data, field::FULL_PACKET_STRING_TABLE)? {
					let snap = check_snapshot(schema, named, &mut weapon_h_seq, st_bytes, &expected_tables)
						.with_context(ctx)?;
					seek_table = SeekTable::from_snapshot(frame.tick_i32(), &snap);
				}

				let stream = netmsg::split(packet::stream(frame.cmd, &data)?).with_context(ctx)?;
				let mut seen_net_tick = false;
				for message in &stream.messages {
					if !is_full_packet && frame.cmd == cmd::PACKET {
						match message.msg_type {
							msg::NET_TICK => seen_net_tick = true,
							msg::UM_PARTICLE_MANAGER | msg::CS_UM_WEAPON_MAG_DROP => ensure!(
								!seen_net_tick,
								"{}: effect message {} appears after NET_TICK",
								ctx(),
								message.msg_type
							),
							_ => {}
						}
					}
					if let Some(manifest_tag) = manifest_field_for(message.msg_type)
						&& let Some(manifest_bytes) = pb::get_bytes(&message.payload, manifest_tag)?
					{
						check_manifest(manifest_bytes, &target.remap).with_context(ctx)?;
					}
					match message.msg_type {
						msg::SVC_SERVER_INFO => {
							let proto =
								pb::get_varint(&message.payload, field::SERVER_INFO_PROTOCOL)?.map_or(0, pb::int32);
							ensure!(
								proto as u32 == TARGET_PATCH,
								"{}: svc_ServerInfo has protocol {}",
								ctx(),
								demo::format_patch(proto)
							);
							let max_classes =
								pb::get_varint(&message.payload, field::SERVER_INFO_MAX_CLASSES)?.unwrap_or(0) as u32;
							ensure!(
								max_classes == target.max_classes,
								"{}: svc_ServerInfo has max_classes {max_classes}, expected {}",
								ctx(),
								target.max_classes
							);
						}
						msg::SVC_CLEAR_ALL_STRING_TABLES if !is_full_packet => {
							tables.clear();
						}
						msg::SVC_CREATE_STRING_TABLE if !is_full_packet => {
							let fmt = string_tables::parse_table_format(&message.payload)?;
							let (table_data, count, _) = string_tables::decode_create_data(&message.payload)?;
							if frame.cmd == cmd::SIGNON_PACKET {
								if fmt.name == ANIM_TASK_TYPES_TABLE {
									signon_anim_tasks_created = true;
								} else if fmt.name == ANIM_ASSET_DATA_TABLE {
									signon_anim_assets_created = true;
								}
							}
							check_table_stream(
								schema,
								named,
								&mut weapon_h_seq,
								&table_data,
								count,
								&fmt,
								&expected_tables,
							)
							.with_context(ctx)?;
							tables.push(fmt);
						}
						msg::SVC_UPDATE_STRING_TABLE => {
							let (table_id, table_data, count) = string_tables::decode_update_data(&message.payload)?;
							let fmt = usize::try_from(table_id)
								.ok()
								.and_then(|id| tables.get(id))
								.context("update of unknown string table")?
								.clone();
							check_table_stream(schema, named, &mut weapon_h_seq, table_data, count, &fmt, &[])
								.with_context(ctx)?;
							if fmt.name == INSTANCE_BASELINE_TABLE
								&& let Some(seek) = &mut seek_table
							{
								seek.apply_update(table_data, count, &fmt).with_context(ctx)?;
							}
						}
						msg::SVC_PACKET_ENTITIES => {
							let mut state = if is_full_packet {
								live_classes.clone()
							} else {
								std::mem::take(&mut live_classes)
							};
							let before_pvs = (!is_full_packet).then(|| state.clone());
							let decoded = field_ops::decode_packet_entities_cached(
								schema,
								&mut state,
								&message.payload,
								&mut scratch,
							)
							.with_context(ctx)?;
							if let Some(before) = &before_pvs {
								ensure!(
									before.first_out_of_pvs(&decoded.entries).is_none(),
									"{}: delta packet updates an out-of-PVS entity",
									ctx()
								);
							}
							let expected_serialized = codec::serialized_entities(&decoded.entries, &decoded.field_bits);
							let actual_serialized =
								pb::get_bytes(&message.payload, field::PACKET_ENTITIES_SERIALIZED_ENTITIES)?
									.unwrap_or_default();
							ensure!(
								actual_serialized == expected_serialized.as_slice(),
								"{}: serialized_entities does not match entity_data",
								ctx()
							);

							for entry in &decoded.entries {
								let (is_create, class_id, fields) = match &entry.command {
									Command::Create { class_id, fields, .. } => {
										if *class_id == pawn_class_id {
											any_pawn_created = true;
											for expected in &target.pawn_static_ag2 {
												let actual = fields
													.iter()
													.find(|f| f.path == expected.path)
													.with_context(|| {
														format!(
															"{}: CCSPlayerPawn Create lacks {}",
															ctx(),
															named.describe_path(*class_id, &expected.path)
														)
													})?;
												let ok = actual.value == expected.value
													|| (expected.path == recipe_paths.version
														&& actual.value == crate::codec::Bits::zigzag(0));
												ensure!(
													ok,
													"{}: CCSPlayerPawn Create {} does not match pawn_static_ag2",
													ctx(),
													named.describe_path(*class_id, &expected.path)
												);
											}
										}
										(true, *class_id, fields)
									}
									Command::Update { fields, .. } => (
										false,
										state.get(entry.index).with_context(|| {
											format!("{}: update of unknown entity {}", ctx(), entry.index)
										})?,
										fields,
									),
									Command::Delete => {
										if !is_full_packet {
											live_recipes.remove(&entry.index);
										}
										continue;
									}
									_ => continue,
								};
								if class_id == pawn_class_id {
									let validated = if is_full_packet {
										PawnRecipeState::default()
											.apply_and_validate(schema, pawn_class_id, &recipe_paths, fields)
											.with_context(|| format!("{}: pawn {}", ctx(), entry.index))?
									} else {
										if is_create {
											live_recipes.remove(&entry.index);
										}
										live_recipes
											.entry(entry.index)
											.or_default()
											.apply_and_validate(schema, pawn_class_id, &recipe_paths, fields)
											.with_context(|| format!("{}: pawn {}", ctx(), entry.index))?
									};
									any_recipes_validated |= validated;
								}
								if let Some(h_seq) = weapon_h_seq_for(schema, named, &mut weapon_h_seq, class_id) {
									ensure!(
										!fields.iter().any(|f| f.path == h_seq),
										"{}: weapon {} still contains m_animationController/m_hSequence",
										ctx(),
										schema.class_name(class_id)
									);
								}
								for fv in fields {
									let is_model = *is_model_field.entry((class_id, fv.path)).or_insert_with(|| {
										named
											.describe_path(class_id, &fv.path)
											.ends_with("m_modelState/m_hModel")
									});
									if is_model {
										ensure!(
											!target
												.remap
												.id_map
												.contains_key(&field_ops::read_resource_id(&fv.value)),
											"{}: {} still references an old unmapped model",
											ctx(),
											named.describe_path(class_id, &fv.path)
										);
									}
								}
							}

							if !is_full_packet {
								live_classes = state;
							}
						}
						_ => {}
					}
				}
			}
			_ => {}
		}
		Ok(())
	})?;

	ensure!(
		signon_anim_tasks_created,
		"output lacks sign-on svc_CreateStringTable for {ANIM_TASK_TYPES_TABLE}"
	);
	ensure!(
		signon_anim_assets_created,
		"output lacks sign-on svc_CreateStringTable for {ANIM_ASSET_DATA_TABLE}"
	);
	ensure!(
		!any_pawn_created || any_recipes_validated,
		"output created CCSPlayerPawn(s) but validated zero AG2 pose recipes"
	);
	Ok(())
}
