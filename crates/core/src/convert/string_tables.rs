#![cfg_attr(not(feature = "pack-assets"), allow(dead_code, unused_imports))]

use crate::codec::{self, Schema};
use crate::demo::packet::msg;
use crate::demo::stringtable::{self, IndexStep, Key, TableFormat};
use crate::demo::{NetMessage, pb};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};

pub const INSTANCE_BASELINE_TABLE: &str = "instancebaseline";
pub(crate) const USERINFO_TABLE: &str = "userinfo";
pub const ANIM_TASK_TYPES_TABLE: &str = "AnimTaskTypes";
pub const ANIM_ASSET_DATA_TABLE: &str = "AnimAssetData";

const PLAYER_INFO_USERID_TAG: u32 = 3;
const LEGACY_USERID_PREFIX: u64 = 0xFF00;

// CSVCMsg_CreateStringTable / CSVCMsg_UpdateStringTable protobuf field tags:
// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
mod create_tag {
	pub(super) const NAME: u32 = 1;
	pub(super) const NUM_ENTRIES: u32 = 2;
	pub(super) const USER_DATA_FIXED_SIZE: u32 = 3;
	pub(super) const USER_DATA_SIZE: u32 = 4;
	pub(super) const USER_DATA_SIZE_BITS: u32 = 5;
	pub(super) const FLAGS: u32 = 6;
	pub(super) const STRING_DATA: u32 = 7;
	pub(super) const UNCOMPRESSED_SIZE: u32 = 8;
	pub(super) const DATA_COMPRESSED: u32 = 9;
	pub(super) const USING_VARINT_BITCOUNTS: u32 = 10;
}

mod update_tag {
	pub(super) const TABLE_ID: u32 = 1;
	pub(super) const NUM_CHANGED_ENTRIES: u32 = 2;
	pub(super) const STRING_DATA: u32 = 3;
}

fn read_i32(bytes: &[u8], tag: u32) -> Result<i32> {
	Ok(pb::get_varint(bytes, tag)?.map_or(0, pb::int32))
}

pub fn parse_table_format(payload: &[u8]) -> Result<TableFormat> {
	Ok(TableFormat {
		name: pb::get_str(payload, create_tag::NAME)?.unwrap_or_default().to_string(),
		flags: read_i32(payload, create_tag::FLAGS)?,
		fixed_size: read_i32(payload, create_tag::USER_DATA_FIXED_SIZE)? != 0,
		size_bits: read_i32(payload, create_tag::USER_DATA_SIZE_BITS)?,
		varint_bitcounts: read_i32(payload, create_tag::USING_VARINT_BITCOUNTS)? != 0,
	})
}

pub fn decode_create_data(payload: &[u8]) -> Result<(Vec<u8>, i32, bool)> {
	let compressed = read_i32(payload, create_tag::DATA_COMPRESSED)? != 0;
	let raw = pb::get_bytes(payload, create_tag::STRING_DATA)?.unwrap_or_default();
	let data = if compressed {
		snap::raw::Decoder::new()
			.decompress_vec(raw)
			.context("snappy string table")?
	} else {
		raw.to_vec()
	};
	let count = read_i32(payload, create_tag::NUM_ENTRIES)?;
	Ok((data, count, compressed))
}

pub fn decode_update_data(payload: &[u8]) -> Result<(i32, &[u8], i32)> {
	let table_id = read_i32(payload, update_tag::TABLE_ID)?;
	let count = read_i32(payload, update_tag::NUM_CHANGED_ENTRIES)?;
	let data = pb::get_bytes(payload, update_tag::STRING_DATA)?.unwrap_or_default();
	Ok((table_id, data, count))
}

pub fn parse_baseline_key(key: &[u8]) -> Result<(u32, Option<&str>)> {
	let text = std::str::from_utf8(key).context("baseline key is not UTF-8")?;
	let (class_str, suffix) = match text.split_once(':') {
		Some((c, s)) => (c, Some(s)),
		None => (text, None),
	};
	let class_id = class_str
		.parse::<u32>()
		.with_context(|| format!("invalid baseline key {text:?}"))?;
	Ok((class_id, suffix))
}

pub(crate) enum BaselineEvent<'a> {
	Cleared,
	Entry { key: &'a [u8], data: &'a [u8] },
}

// Follows live `instancebaseline` string-table messages without rewriting them.
#[derive(Default)]
pub(crate) struct BaselineObserver {
	tables: Vec<TableFormat>,
	baseline_keys: BTreeMap<i32, Vec<u8>>,
}

impl BaselineObserver {
	pub(crate) fn observe_message(
		&mut self,
		message: &NetMessage,
		mut on_event: impl FnMut(BaselineEvent<'_>) -> Result<()>,
	) -> Result<()> {
		match message.msg_type {
			msg::SVC_CLEAR_ALL_STRING_TABLES => {
				self.tables.clear();
				self.baseline_keys.clear();
				on_event(BaselineEvent::Cleared)?;
			}
			msg::SVC_CREATE_STRING_TABLE => {
				let format = parse_table_format(&message.payload)?;
				if format.name == INSTANCE_BASELINE_TABLE {
					self.baseline_keys.clear();
					on_event(BaselineEvent::Cleared)?;
					let (data, count, _) = decode_create_data(&message.payload)?;
					self.emit_entries(&data, count, &format, &mut on_event)?;
				}
				self.tables.push(format);
			}
			msg::SVC_UPDATE_STRING_TABLE => {
				let (table_id, data, count) = decode_update_data(&message.payload)?;
				let format = usize::try_from(table_id)
					.ok()
					.and_then(|id| self.tables.get(id))
					.context("update of unknown string table")?
					.clone();
				if format.name == INSTANCE_BASELINE_TABLE {
					self.emit_entries(data, count, &format, &mut on_event)?;
				}
			}
			_ => {}
		}
		Ok(())
	}

	fn emit_entries(
		&mut self,
		data: &[u8],
		count: i32,
		format: &TableFormat,
		on_event: &mut impl FnMut(BaselineEvent<'_>) -> Result<()>,
	) -> Result<()> {
		let update = stringtable::decode(data, count, format)?;
		for entry in &update.entries {
			if let Some(key) = &entry.key {
				self.baseline_keys.insert(entry.index, key.full.clone());
			}
			let (Some(key), Some(val)) = (self.baseline_keys.get(&entry.index), &entry.value) else {
				continue;
			};
			let data = val.data()?;
			on_event(BaselineEvent::Entry { key, data: &data })?;
		}
		Ok(())
	}
}

// Static string table taken from a target build and synthesized as both sign-on create and snapshot entries.
pub(crate) struct ReferenceTable {
	pub(crate) name: String,
	pub(crate) create_payload: Vec<u8>,
	pub(crate) items: Vec<(String, Vec<u8>)>,
	pub(crate) flags: i32,
}

impl ReferenceTable {
	pub(crate) fn build(
		name: String,
		format: &TableFormat,
		data_compressed: bool,
		items: Vec<(String, Vec<u8>)>,
	) -> Result<Self> {
		let mut entries = Vec::with_capacity(items.len());
		let mut prev_index = -1;
		for (idx, (key, value)) in items.iter().enumerate() {
			let index = idx as i32;
			let val = if format.fixed_size {
				Some(stringtable::Value::Fixed(value.clone()))
			} else if value.is_empty() {
				None
			} else {
				Some(stringtable::Value::Sized {
					compressed: false,
					bytes: value.clone(),
				})
			};
			entries.push(stringtable::Entry {
				index,
				step: IndexStep::between(prev_index, index)?,
				key: Some(Key::plain(key.as_bytes())),
				value: val,
			});
			prev_index = index;
		}
		let update = stringtable::Update {
			entries,
			pad_bits: 0,
			pad_len: 0,
		};
		let stream = stringtable::encode(&update, format)?;
		let stored = if data_compressed {
			snap::raw::Encoder::new().compress_vec(&stream)?
		} else {
			stream.clone()
		};

		let mut create_payload = Vec::with_capacity(stored.len() + name.len() + 64);
		pb::write_bytes_field(&mut create_payload, create_tag::NAME, name.as_bytes());
		pb::write_varint_field(&mut create_payload, create_tag::NUM_ENTRIES, items.len() as u64);
		pb::write_varint_field(
			&mut create_payload,
			create_tag::USER_DATA_FIXED_SIZE,
			u64::from(format.fixed_size),
		);
		if format.fixed_size {
			pb::write_varint_field(
				&mut create_payload,
				create_tag::USER_DATA_SIZE,
				u32::try_from(format.size_bits)?.div_ceil(8) as u64,
			);
		}
		pb::write_int32_field(&mut create_payload, create_tag::USER_DATA_SIZE_BITS, format.size_bits);
		pb::write_int32_field(&mut create_payload, create_tag::FLAGS, format.flags);
		pb::write_bytes_field(&mut create_payload, create_tag::STRING_DATA, &stored);
		pb::write_varint_field(&mut create_payload, create_tag::UNCOMPRESSED_SIZE, stream.len() as u64);
		pb::write_varint_field(
			&mut create_payload,
			create_tag::DATA_COMPRESSED,
			u64::from(data_compressed),
		);
		pb::write_varint_field(
			&mut create_payload,
			create_tag::USING_VARINT_BITCOUNTS,
			u64::from(format.varint_bitcounts),
		);

		Ok(Self {
			name,
			create_payload,
			items,
			flags: format.flags,
		})
	}
}

pub(crate) enum BaselineDecision {
	Drop,
	Replace { key: Vec<u8>, data: Vec<u8> },
}

pub(crate) fn rewrite_userinfo_value(value: &[u8]) -> Result<Option<Vec<u8>>> {
	if value.is_empty() {
		return Ok(None);
	}
	match pb::get_varint(value, PLAYER_INFO_USERID_TAG)? {
		Some(id) if id & LEGACY_USERID_PREFIX == LEGACY_USERID_PREFIX => {
			Ok(Some(pb::set_varint(value, PLAYER_INFO_USERID_TAG, id & 0xFF)?.0))
		}
		_ => Ok(None),
	}
}

// Tracks active string tables and rewrites `instancebaseline`, `userinfo`, and reference tables.
#[derive(Default, Clone)]
pub(crate) struct BaselineRewriter {
	tables: Vec<TableFormat>,
	removed_slots: BTreeSet<i32>,
	baseline_keys: BTreeMap<i32, Vec<u8>>,
}

impl BaselineRewriter {
	pub(crate) fn has_table(&self, name: &str) -> bool {
		self.tables.iter().any(|t| t.name == name)
	}

	pub(crate) fn inject_missing_creates(
		&mut self,
		messages: &mut Vec<NetMessage>,
		after_idx: usize,
		refs: &[&ReferenceTable],
	) -> Result<bool> {
		let missing: Vec<&ReferenceTable> = refs.iter().copied().filter(|r| !self.has_table(&r.name)).collect();
		if missing.is_empty() {
			return Ok(false);
		}
		for r in &missing {
			self.tables.push(parse_table_format(&r.create_payload)?);
		}
		let creates = missing
			.into_iter()
			.map(|r| NetMessage::new(msg::SVC_CREATE_STRING_TABLE, r.create_payload.clone()));
		messages.splice(after_idx + 1..after_idx + 1, creates);
		Ok(true)
	}

	pub(crate) fn rewrite_message(
		&mut self,
		message: &NetMessage,
		rewrite_userinfo: bool,
		reference_tables: &[&ReferenceTable],
		mut transform: impl FnMut(&[u8], &[u8]) -> Result<BaselineDecision>,
	) -> Result<Option<Vec<u8>>> {
		match message.msg_type {
			msg::SVC_CLEAR_ALL_STRING_TABLES => {
				self.tables.clear();
				self.removed_slots.clear();
				self.baseline_keys.clear();
				Ok(None)
			}
			msg::SVC_CREATE_STRING_TABLE => {
				let format = parse_table_format(&message.payload)?;
				self.tables.push(format.clone());
				if let Some(reference) = reference_tables.iter().find(|r| r.name == format.name) {
					return Ok(Some(reference.create_payload.clone()));
				}
				if format.name == INSTANCE_BASELINE_TABLE {
					self.removed_slots.clear();
					self.baseline_keys.clear();
					let (decoded_bytes, count, compressed) = decode_create_data(&message.payload)?;
					let (stream, kept_count) =
						self.rewrite_baseline_stream(&decoded_bytes, count, &format, &mut transform)?;
					let patched = patch_create_payload(&message.payload, &stream, Some(kept_count), compressed)?;
					return Ok(Some(patched));
				}
				if rewrite_userinfo && format.name == USERINFO_TABLE {
					let (decoded_bytes, count, compressed) = decode_create_data(&message.payload)?;
					let stream = self.rewrite_userinfo_stream(&decoded_bytes, count, &format)?;
					let patched = patch_create_payload(&message.payload, &stream, None, compressed)?;
					return Ok(Some(patched));
				}
				Ok(None)
			}
			msg::SVC_UPDATE_STRING_TABLE => {
				let (table_id, data, count) = decode_update_data(&message.payload)?;
				let format = usize::try_from(table_id)
					.ok()
					.and_then(|id| self.tables.get(id))
					.context("update of unknown string table")?
					.clone();
				if format.name == INSTANCE_BASELINE_TABLE {
					let (stream, kept_count) = self.rewrite_baseline_stream(data, count, &format, &mut transform)?;
					let mut edits = [
						pb::Edit::bytes(update_tag::STRING_DATA, &stream),
						pb::Edit::varint(update_tag::NUM_CHANGED_ENTRIES, kept_count as u64),
					];
					let patched = pb::set_fields(&message.payload, &mut edits)?;
					return Ok(Some(patched));
				}
				if rewrite_userinfo && format.name == USERINFO_TABLE {
					let stream = self.rewrite_userinfo_stream(data, count, &format)?;
					let (patched, _) = pb::set_bytes(&message.payload, update_tag::STRING_DATA, &stream)?;
					return Ok(Some(patched));
				}
				Ok(None)
			}
			_ => Ok(None),
		}
	}

	fn compacted_index(&self, old_index: i32) -> i32 {
		let dropped_before = self.removed_slots.range(..old_index).count() as i32;
		old_index - dropped_before
	}

	fn rewrite_baseline_stream(
		&mut self,
		data: &[u8],
		count: i32,
		format: &TableFormat,
		transform: &mut impl FnMut(&[u8], &[u8]) -> Result<BaselineDecision>,
	) -> Result<(Vec<u8>, i32)> {
		let update = stringtable::decode(data, count, format)?;
		let mut out = stringtable::Update {
			entries: Vec::with_capacity(update.entries.len()),
			pad_bits: 0,
			pad_len: 0,
		};
		let mut prev_index = -1;

		for entry in update.entries {
			ensure!(
				entry.index >= 0,
				"instancebaseline entry has negative index {}",
				entry.index
			);
			if let Some(key) = &entry.key {
				self.baseline_keys.insert(entry.index, key.full.clone());
			}
			let (Some(key_bytes), Some(val)) = (self.baseline_keys.get(&entry.index), &entry.value) else {
				bail!("instancebaseline entry {} missing key or value", entry.index);
			};
			match transform(key_bytes, &val.data()?)? {
				BaselineDecision::Drop => {
					self.removed_slots.insert(entry.index);
				}
				BaselineDecision::Replace {
					key: new_key,
					data: new_data,
				} => {
					self.removed_slots.remove(&entry.index);
					let new_index = self.compacted_index(entry.index);
					let step = IndexStep::between(prev_index, new_index)?;
					prev_index = new_index;
					out.entries.push(stringtable::Entry {
						index: new_index,
						step,
						key: Some(Key::plain(&new_key)),
						value: Some(stringtable::Value::Sized {
							compressed: false,
							bytes: new_data,
						}),
					});
				}
			}
		}

		let kept = out.entries.len() as i32;
		Ok((stringtable::encode(&out, format)?, kept))
	}

	fn rewrite_userinfo_stream(&mut self, data: &[u8], count: i32, format: &TableFormat) -> Result<Vec<u8>> {
		let mut update = stringtable::decode(data, count, format)?;
		for entry in &mut update.entries {
			if let Some(val) = &entry.value
				&& let Some(rewritten) = rewrite_userinfo_value(&val.data()?)?
			{
				entry.value = Some(stringtable::Value::Sized {
					compressed: false,
					bytes: rewritten,
				});
			}
		}
		update.pad_bits = 0;
		update.pad_len = 0;
		stringtable::encode(&update, format)
	}
}

fn patch_create_payload(payload: &[u8], stream: &[u8], count: Option<i32>, compressed: bool) -> Result<Vec<u8>> {
	let stored = if compressed {
		snap::raw::Encoder::new().compress_vec(stream)?
	} else {
		stream.to_vec()
	};
	match count {
		Some(kept) => {
			let mut edits = [
				pb::Edit::bytes(create_tag::STRING_DATA, &stored),
				pb::Edit::varint(create_tag::UNCOMPRESSED_SIZE, stream.len() as u64),
				pb::Edit::varint(create_tag::NUM_ENTRIES, kept as u64),
			];
			pb::set_fields(payload, &mut edits)
		}
		None => {
			let mut edits = [
				pb::Edit::bytes(create_tag::STRING_DATA, &stored),
				pb::Edit::varint(create_tag::UNCOMPRESSED_SIZE, stream.len() as u64),
			];
			pb::set_fields(payload, &mut edits)
		}
	}
}

#[derive(Debug, Default)]
pub(crate) struct SnapshotItem {
	pub(crate) key: Option<String>,
	pub(crate) data: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
pub(crate) struct SnapshotTable {
	pub(crate) name: Option<String>,
	pub(crate) items: Vec<SnapshotItem>,
	pub(crate) items_clientside: Vec<SnapshotItem>,
	pub(crate) flags: Option<i32>,
}

// `CDemoStringTables` snapshot codec (used in both `DEM_StringTables` and `DEM_FullPacket`).
#[derive(Debug, Default)]
pub(crate) struct StringTableSnapshot {
	pub(crate) tables: Vec<SnapshotTable>,
}

fn utf8_string(bytes: &[u8]) -> Result<String> {
	String::from_utf8(bytes.to_vec()).context("string table snapshot: invalid UTF-8")
}

impl SnapshotItem {
	fn decode(bytes: &[u8]) -> Result<Self> {
		let mut item = Self::default();
		for field in pb::fields(bytes) {
			let field = field?;
			match (field.number, field.bytes()) {
				(1, Some(key)) => item.key = Some(utf8_string(key)?),
				(2, Some(data)) => item.data = Some(data.to_vec()),
				_ => {}
			}
		}
		Ok(item)
	}

	fn encode(&self, out: &mut Vec<u8>) {
		if let Some(key) = &self.key {
			pb::write_bytes_field(out, 1, key.as_bytes());
		}
		if let Some(data) = &self.data {
			pb::write_bytes_field(out, 2, data);
		}
	}
}

impl StringTableSnapshot {
	pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
		let mut snap = Self::default();
		for field in pb::fields(bytes) {
			let field = field?;
			let Some(table_bytes) = field.bytes().filter(|_| field.number == 1) else {
				continue;
			};
			let mut table = SnapshotTable::default();
			for tf in pb::fields(table_bytes) {
				let tf = tf?;
				match (tf.number, tf.value) {
					(1, pb::Value::Len(name)) => table.name = Some(utf8_string(name)?),
					(2, pb::Value::Len(item)) => table.items.push(SnapshotItem::decode(item)?),
					(3, pb::Value::Len(item)) => table.items_clientside.push(SnapshotItem::decode(item)?),
					(4, pb::Value::Varint(flags)) => table.flags = Some(pb::int32(flags)),
					_ => {}
				}
			}
			snap.tables.push(table);
		}
		Ok(snap)
	}

	pub(crate) fn encode(&self) -> Vec<u8> {
		let mut out = Vec::new();
		let mut item_buf = Vec::new();
		for table in &self.tables {
			let mut table_buf = Vec::new();
			if let Some(name) = &table.name {
				pb::write_bytes_field(&mut table_buf, 1, name.as_bytes());
			}
			for (field_num, items) in [(2, &table.items), (3, &table.items_clientside)] {
				for item in items {
					item_buf.clear();
					item.encode(&mut item_buf);
					pb::write_bytes_field(&mut table_buf, field_num, &item_buf);
				}
			}
			if let Some(flags) = table.flags {
				pb::write_int32_field(&mut table_buf, 4, flags);
			}
			pb::write_bytes_field(&mut out, 1, &table_buf);
		}
		out
	}
}

pub(crate) fn rewrite_snapshot(
	bytes: &[u8],
	mut linear: Option<&mut BaselineRewriter>,
	rewrite_userinfo: bool,
	reference_tables: &[&ReferenceTable],
	mut transform: impl FnMut(&[u8], &[u8]) -> Result<BaselineDecision>,
) -> Result<Vec<u8>> {
	let mut snapshot = StringTableSnapshot::decode(bytes)?;
	ensure!(
		snapshot.encode() == bytes,
		"string table snapshot failed canonical protobuf round-trip"
	);

	for table in snapshot
		.tables
		.iter_mut()
		.filter(|t| t.name.as_deref() == Some(INSTANCE_BASELINE_TABLE))
	{
		// Compact clips can publish a complete DEM_StringTables snapshot, then
		// send only sparse network updates. Rebuild the source slot map before
		// filtering so skipped entries also count toward subsequent indices.
		// A DEM_FullPacket is a separate seek path and must not reset this map.
		if let Some(state) = linear.as_deref_mut() {
			state.baseline_keys.clear();
			state.removed_slots.clear();
		}
		for (slot, mut item) in std::mem::take(&mut table.items).into_iter().enumerate() {
			let key = item.key.as_deref().unwrap_or("");
			let data = item.data.as_deref().unwrap_or(&[]);
			let decision = transform(key.as_bytes(), data)?;
			if let Some(state) = linear.as_deref_mut() {
				let index = i32::try_from(slot)?;
				state.baseline_keys.insert(index, key.as_bytes().to_vec());
				if matches!(decision, BaselineDecision::Drop) {
					state.removed_slots.insert(index);
				}
			}
			match decision {
				BaselineDecision::Drop => {}
				BaselineDecision::Replace {
					key: new_key,
					data: new_data,
				} => {
					item.key = Some(String::from_utf8(new_key)?);
					item.data = Some(new_data);
					table.items.push(item);
				}
			}
		}
	}

	if rewrite_userinfo {
		for table in snapshot
			.tables
			.iter_mut()
			.filter(|t| t.name.as_deref() == Some(USERINFO_TABLE))
		{
			for item in &mut table.items {
				if let Some(data) = item.data.as_deref()
					&& let Some(rewritten) = rewrite_userinfo_value(data)?
				{
					item.data = Some(rewritten);
				}
			}
		}
	}

	for reference in reference_tables {
		let items: Vec<SnapshotItem> = reference
			.items
			.iter()
			.map(|(key, data)| SnapshotItem {
				key: Some(key.clone()),
				data: Some(data.clone()),
			})
			.collect();
		if let Some(existing) = snapshot
			.tables
			.iter_mut()
			.find(|t| t.name.as_deref() == Some(reference.name.as_str()))
		{
			existing.items = items;
		} else {
			let insert_at = if reference.name == ANIM_ASSET_DATA_TABLE {
				snapshot
					.tables
					.iter()
					.position(|t| t.name.as_deref() == Some(ANIM_TASK_TYPES_TABLE))
					.map_or(snapshot.tables.len(), |idx| idx + 1)
			} else {
				snapshot.tables.len()
			};
			snapshot.tables.insert(
				insert_at,
				SnapshotTable {
					name: Some(reference.name.clone()),
					items,
					items_clientside: Vec::new(),
					flags: Some(reference.flags),
				},
			);
		}
	}

	Ok(snapshot.encode())
}

pub(crate) fn check_baseline_roundtrip(schema: &Schema, key: &[u8], data: &[u8]) -> Result<()> {
	let (class_id, _) = parse_baseline_key(key)?;
	let (fields, pad) = codec::decode_fields(schema, class_id, data)
		.with_context(|| format!("decode baseline of {}", schema.class_name(class_id)))?;
	ensure!(
		codec::encode_fields(&fields, Some(&pad))? == data,
		"baseline of {} does not re-encode to its bytes",
		schema.class_name(class_id)
	);
	Ok(())
}

// Tracks `instancebaseline` keys loaded on a seek to each `DEM_FullPacket` checkpoint and verifies
// subsequent `svc_UpdateStringTable` updates hit matching class keys (issue #44).
pub(crate) struct SeekTable {
	tick: i32,
	keys: Vec<String>,
}

impl SeekTable {
	pub(crate) fn from_snapshot(tick: i32, snapshot: &StringTableSnapshot) -> Option<Self> {
		let table = snapshot
			.tables
			.iter()
			.find(|t| t.name.as_deref() == Some(INSTANCE_BASELINE_TABLE))?;
		let keys = table
			.items
			.iter()
			.map(|item| item.key.clone().unwrap_or_default())
			.collect();
		Some(Self { tick, keys })
	}

	pub(crate) fn apply_update(&mut self, data: &[u8], count: i32, format: &TableFormat) -> Result<()> {
		for entry in stringtable::decode(data, count, format)?.entries {
			let key = entry.key.map(|k| String::from_utf8_lossy(&k.full).into_owned());
			match (self.keys.get(entry.index as usize), key) {
				(Some(held), Some(incoming)) => ensure!(
					*held == incoming,
					"instancebaseline update at entry {} names class {incoming}; after seek to tick {} client holds class {held}",
					entry.index,
					self.tick
				),
				(Some(_), None) => {}
				(None, key) => self.keys.push(key.unwrap_or_default()),
			}
		}
		Ok(())
	}
}

#[test]
fn sparse_update_uses_drops_from_linear_snapshot_only() -> Result<()> {
	let snapshot = StringTableSnapshot {
		tables: vec![SnapshotTable {
			name: Some(INSTANCE_BASELINE_TABLE.to_owned()),
			items: ["1", "2:1", "2:2", "3"]
				.into_iter()
				.map(|key| SnapshotItem {
					key: Some(key.to_owned()),
					data: Some(vec![1]),
				})
				.collect(),
			..Default::default()
		}],
	}
	.encode();
	let mut linear = BaselineRewriter::default();
	let compacted = rewrite_snapshot(&snapshot, Some(&mut linear), false, &[], |key, val| {
		Ok(if key.starts_with(b"2:") {
			BaselineDecision::Drop
		} else {
			BaselineDecision::Replace {
				key: key.to_vec(),
				data: val.to_vec(),
			}
		})
	})?;
	assert_eq!(linear.compacted_index(3), 1);
	assert_eq!(linear.baseline_keys[&3], b"3");
	assert_eq!(
		StringTableSnapshot::decode(&compacted)?.tables[0].items[1]
			.key
			.as_deref(),
		Some("3")
	);
	let mut seek = linear.clone();
	rewrite_snapshot(&snapshot, Some(&mut seek), false, &[], |_, _| {
		Ok(BaselineDecision::Drop)
	})?;
	assert_eq!(seek.removed_slots.len(), 4);
	assert_eq!(linear.compacted_index(3), 1);
	Ok(())
}
