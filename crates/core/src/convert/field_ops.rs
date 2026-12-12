#![cfg_attr(not(feature = "pack-assets"), allow(dead_code))]

use crate::codec::{
	self, Bits, Command, DecodeScratch, Decoded, Decoder, EntityClasses, Entry, FieldValue, Path, Schema, Value,
};
use crate::demo::packet::field;
use crate::demo::pb;
use anyhow::{Result, bail, ensure};

const INVALID_ENTITY_HANDLE: u32 = 0xFF_FFFF;
const ENTITY_INDEX_MASK: u32 = 0x3FFF;

pub fn decode_packet_entities_with_pvs(
	schema: &Schema,
	classes: &mut EntityClasses,
	payload: &[u8],
) -> Result<(Decoded, bool)> {
	let mut scratch = DecodeScratch::default();
	decode_packet_entities_with_pvs_cached(schema, classes, payload, &mut scratch)
}

pub(crate) fn decode_packet_entities_with_pvs_cached(
	schema: &Schema,
	classes: &mut EntityClasses,
	payload: &[u8],
	scratch: &mut DecodeScratch,
) -> Result<(Decoded, bool)> {
	let mut data: &[u8] = &[];
	let mut updated_entries = 0i32;
	let mut has_pvs = false;
	for fl in pb::fields(payload) {
		let fl = fl?;
		match fl.number {
			field::PACKET_ENTITIES_ENTITY_DATA => {
				if let Some(b) = fl.bytes() {
					data = b;
				}
			}
			field::PACKET_ENTITIES_UPDATED_ENTRIES => {
				if let Some(v) = fl.varint() {
					updated_entries = pb::int32(v);
				}
			}
			field::PACKET_ENTITIES_HAS_PVS_VIS_BITS => {
				if let Some(v) = fl.varint() {
					has_pvs = pb::int32(v) != 0;
				}
			}
			_ => {}
		}
	}
	let decoded = codec::decode_entity_data_with_scratch(schema, classes, data, updated_entries, has_pvs, scratch)?;
	Ok((decoded, has_pvs))
}

#[cfg(feature = "pack-assets")]
pub(crate) fn take_or_decode_entities(
	carried: Option<Decoded>,
	schema: &Schema,
	classes: &mut EntityClasses,
	payload: &[u8],
	scratch: &mut DecodeScratch,
) -> Result<Decoded> {
	if let Some(decoded) = carried {
		classes.follow(&decoded.entries)?;
		return Ok(decoded);
	}
	decode_packet_entities_cached(schema, classes, payload, scratch)
}

pub(crate) fn decode_packet_entities_cached(
	schema: &Schema,
	classes: &mut EntityClasses,
	payload: &[u8],
	scratch: &mut DecodeScratch,
) -> Result<Decoded> {
	let (decoded, has_pvs) = decode_packet_entities_with_pvs_cached(schema, classes, payload, scratch)?;
	ensure!(!has_pvs, "svc_PacketEntities has legacy PVS visibility bits");
	Ok(decoded)
}

pub fn decode_packet_entities(schema: &Schema, classes: &mut EntityClasses, payload: &[u8]) -> Result<Decoded> {
	let (decoded, has_pvs) = decode_packet_entities_with_pvs(schema, classes, payload)?;
	ensure!(!has_pvs, "svc_PacketEntities has legacy PVS visibility bits");
	Ok(decoded)
}

pub(crate) fn read_varint(bits: &Bits, max_bytes: usize) -> u64 {
	let mut out = 0u64;
	for (idx, &byte) in bits.bytes().iter().enumerate().take(max_bytes) {
		out |= u64::from(byte & 0x7f) << (7 * idx);
		if byte & 0x80 == 0 {
			break;
		}
	}
	out
}

pub(crate) fn read_resource_id(bits: &Bits) -> u64 {
	read_varint(bits, 10)
}

pub(crate) fn read_zigzag32(bits: &Bits) -> Result<i32> {
	crate::codec::decoder::read_zigzag32(&mut bits.reader())
}

pub(crate) fn check_fixed(schema: &Schema, class_id: u32, path: &Path, bits: &Bits, expected: Value) -> Result<()> {
	let got = decode_value(schema, class_id, path, bits)?;
	anyhow::ensure!(
		got == expected,
		"{} {path:?}: fixed value decodes as {got:?}, not {expected:?}",
		schema.class_name(class_id)
	);
	Ok(())
}

pub(crate) fn parse_entity_handle(raw: u64) -> Option<(u32, i32)> {
	let handle = raw as u32;
	((handle & INVALID_ENTITY_HANDLE) != INVALID_ENTITY_HANDLE).then_some((handle, (handle & ENTITY_INDEX_MASK) as i32))
}

pub(crate) fn read_entity_handle(bits: &Bits) -> Option<(u32, i32)> {
	parse_entity_handle(read_varint(bits, 5))
}

pub(crate) fn read_entity_handle_index(bits: &Bits) -> Option<i32> {
	read_entity_handle(bits).map(|(_, idx)| idx)
}

pub fn decode_value(schema: &Schema, class_id: u32, path: &Path, bits: &Bits) -> Result<Value> {
	schema.decoder(class_id, path)?.decode(&mut bits.reader(), &schema.qf)
}

#[inline]
pub(crate) fn decode_f32_with(dec: Decoder, schema: &Schema, bits: &Bits) -> Result<f32> {
	match dec.decode(&mut bits.reader(), &schema.qf)? {
		Value::F32(v) => Ok(v),
		other => bail!("expected f32, got {other:?}"),
	}
}

#[inline]
pub(crate) fn decode_u32_with(dec: Decoder, schema: &Schema, bits: &Bits) -> Result<u32> {
	match dec.decode(&mut bits.reader(), &schema.qf)? {
		Value::U32(v) => Ok(v),
		Value::I32(v) => Ok(v as u32),
		Value::U64(v) => Ok(v as u32),
		Value::Bool(v) => Ok(u32::from(v)),
		other => bail!("expected u32, got {other:?}"),
	}
}

#[inline]
pub(crate) fn decode_u64_with(dec: Decoder, schema: &Schema, bits: &Bits) -> Result<u64> {
	match dec.decode(&mut bits.reader(), &schema.qf)? {
		Value::U64(v) => Ok(v),
		Value::U32(v) => Ok(u64::from(v)),
		Value::Bool(v) => Ok(u64::from(v)),
		other => bail!("expected u64, got {other:?}"),
	}
}

pub(crate) fn decode_f32(schema: &Schema, class_id: u32, path: &Path, bits: &Bits) -> Result<f32> {
	decode_f32_with(schema.decoder(class_id, path)?, schema, bits)
}

pub fn decode_u32(schema: &Schema, class_id: u32, path: &Path, bits: &Bits) -> Result<u32> {
	decode_u32_with(schema.decoder(class_id, path)?, schema, bits)
}

pub(crate) fn decode_u64(schema: &Schema, class_id: u32, path: &Path, bits: &Bits) -> Result<u64> {
	decode_u64_with(schema.decoder(class_id, path)?, schema, bits)
}

// Maintains a path-sorted entity field list for O(log n) updates and body-group array writes.
pub(crate) struct FieldEditor<'a>(&'a mut Vec<FieldValue>);

impl<'a> FieldEditor<'a> {
	pub(crate) fn new(fields: &'a mut Vec<FieldValue>) -> Self {
		Self(fields)
	}

	pub(crate) fn find(&self, path: &Path) -> Option<&Bits> {
		self.0.iter().find(|f| f.path == *path).map(|f| &f.value)
	}

	pub(crate) fn upsert(&mut self, path: Path, value: Bits) {
		let entry = FieldValue { path, value };
		match self
			.0
			.binary_search_by(|existing| existing.path.as_slice().cmp(path.as_slice()))
		{
			Ok(idx) => self.0[idx] = entry,
			Err(idx) => self.0.insert(idx, entry),
		}
	}

	pub(crate) fn upsert_all(&mut self, items: impl IntoIterator<Item = FieldValue>) {
		let iter = items.into_iter();
		let (lo, _) = iter.size_hint();
		if lo <= 2 && self.0.len() <= 8 {
			for item in iter {
				self.upsert(item.path, item.value);
			}
			return;
		}
		let start = self.0.len();
		self.0.extend(iter);
		if self.0.len() == start {
			return;
		}
		// Stable sort preserves insertion order so later upserts overwrite earlier ones on duplicate paths.
		self.0.sort_by(|a, b| a.path.as_slice().cmp(b.path.as_slice()));
		// Deduplicate keeping the last entry for each path.
		let mut write = 0usize;
		let len = self.0.len();
		for read in 0..len {
			if read + 1 < len && self.0[read].path == self.0[read + 1].path {
				continue;
			}
			if write != read {
				self.0.swap(write, read);
			}
			write += 1;
		}
		self.0.truncate(write);
	}

	pub(crate) fn copy_if_present(&mut self, from: &Path, to: Path) {
		if let Some(value) = self.find(from).cloned() {
			self.upsert(to, value);
		}
	}

	pub(crate) fn set_body_group_choices(&mut self, base_path: &Path, choices: &[u32]) {
		let prefix = base_path.as_slice();
		self.0.retain(|f| !f.path.as_slice().starts_with(prefix));
		self.upsert(*base_path, Bits::varint(choices.len() as u64));
		for (elem_idx, &choice) in choices.iter().enumerate() {
			let mut elem_path = prefix.to_vec();
			elem_path.push(elem_idx as i32);
			// Body-group choices are zigzag-encoded signed varints; non-negative values encode as `2 * choice`.
			self.upsert(Path::from_slice(&elem_path), Bits::varint(u64::from(choice) * 2));
		}
	}
}

// Merges synthesized fields into an entity's packet entry, creating an Update entry if needed.
pub(crate) fn merge_entity_fields(entries: &mut Vec<Entry>, entity_index: i32, mut new_fields: Vec<FieldValue>) {
	match entries.binary_search_by_key(&entity_index, |e| e.index) {
		Ok(idx) => match &mut entries[idx].command {
			Command::Create { fields, .. } | Command::Update { fields, .. } => {
				FieldEditor::new(fields).upsert_all(new_fields);
			}
			Command::Leave | Command::Delete | Command::UpdateNoFields { .. } => {}
		},
		Err(insert_at) => {
			new_fields.sort_by(|a, b| a.path.as_slice().cmp(b.path.as_slice()));
			entries.insert(
				insert_at,
				Entry {
					index: entity_index,
					command: Command::Update {
						pvs_high_bit: None,
						fields: new_fields,
					},
				},
			);
		}
	}
}
