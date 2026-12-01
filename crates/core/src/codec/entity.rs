// `svc_PacketEntities` entry framing follows LaihoE/demoparser (MIT):
// https://github.com/LaihoE/demoparser/blob/8035c3d9c61e00fb6634f76541e535f64f0f4d3f/src/parser/src/second_pass/entities.rs

use crate::codec::bits::Bits;
use crate::codec::decoder::read_varint32;
use crate::codec::path::{self, Path};
use crate::codec::schema::Schema;
use crate::demo::bits::{BitReader, BitWriter};
use crate::demo::pb;
use anyhow::{Context, Result, bail, ensure};

const SERIAL_BITS: u32 = 17;
const MAX_ENTITY_INDEX: usize = 1 << 16;

const CMD_UPDATE: u32 = 0b00;
const CMD_LEAVE: u32 = 0b01;
const CMD_CREATE: u32 = 0b10;
const CMD_DELETE: u32 = 0b11;

// CSVCMsg_PacketEntities.non_transmitted_entities:
// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
const TAG_NON_TRANSMITTED_ENTITIES: u32 = 19;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldValue {
	pub path: Path,
	pub value: Bits,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
	// Pre-14089 streams carry 2-bit PVS flags (bit 0 = 0 here; `pvs_high_bit` preserves bit 1).
	Update {
		pvs_high_bit: Option<bool>,
		fields: Vec<FieldValue>,
	},
	// Pre-14089 PVS-only update (bit 0 set); no field section follows.
	UpdateNoFields {
		pvs_high_bit: bool,
	},
	Create {
		class_id: u32,
		serial: u32,
		unknown: u32,
		fields: Vec<FieldValue>,
	},
	// Entity leaves PVS while staying live until deleted or re-created.
	Leave,
	Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
	pub index: i32,
	pub command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EntitySlot {
	class_id: u32,
	in_pvs: bool,
}

// Tracks live entity classes and PVS visibility across delta packets; cloneable for DEM_FullPacket.
#[derive(Clone, Default, Debug)]
pub struct EntityClasses {
	slots: Vec<Option<EntitySlot>>,
	out_of_pvs_count: usize,
}

impl EntityClasses {
	#[inline]
	pub fn get(&self, index: i32) -> Option<u32> {
		let slot = usize::try_from(index).ok()?;
		self.slots.get(slot)?.map(|entry| entry.class_id)
	}

	pub fn insert(&mut self, index: i32, class_id: u32) -> Result<()> {
		let slot = usize::try_from(index)
			.ok()
			.filter(|&slot| slot < MAX_ENTITY_INDEX)
			.with_context(|| format!("entity index {index} out of range"))?;
		if slot >= self.slots.len() {
			self.slots.resize(slot + 1, None);
		}
		if matches!(self.slots[slot], Some(prev) if !prev.in_pvs) {
			self.out_of_pvs_count -= 1;
		}
		self.slots[slot] = Some(EntitySlot { class_id, in_pvs: true });
		Ok(())
	}

	pub fn leave(&mut self, index: i32) {
		if let Some(Some(slot)) = usize::try_from(index).ok().and_then(|idx| self.slots.get_mut(idx))
			&& slot.in_pvs
		{
			slot.in_pvs = false;
			self.out_of_pvs_count += 1;
		}
	}

	pub fn remove(&mut self, index: i32) {
		if let Some(slot) = usize::try_from(index).ok().and_then(|idx| self.slots.get_mut(idx)) {
			if matches!(*slot, Some(prev) if !prev.in_pvs) {
				self.out_of_pvs_count -= 1;
			}
			*slot = None;
		}
	}

	pub fn iter(&self) -> impl Iterator<Item = (i32, u32)> + '_ {
		self.slots
			.iter()
			.enumerate()
			.filter_map(|(idx, slot)| slot.map(|entry| (idx as i32, entry.class_id)))
	}

	#[inline]
	pub fn has_out_of_pvs(&self) -> bool {
		self.out_of_pvs_count > 0
	}

	#[inline]
	pub fn is_out_of_pvs(&self, index: i32) -> bool {
		if self.out_of_pvs_count == 0 {
			return false;
		}
		usize::try_from(index)
			.ok()
			.and_then(|idx| self.slots.get(idx).copied().flatten())
			.is_some_and(|entry| !entry.in_pvs)
	}

	pub fn first_out_of_pvs<'e>(&self, entries: &'e [Entry]) -> Option<&'e Entry> {
		entries
			.iter()
			.find(|entry| !matches!(entry.command, Command::Create { .. }) && self.is_out_of_pvs(entry.index))
	}

	pub fn follow(&mut self, entries: &[Entry]) -> Result<()> {
		for entry in entries {
			match entry.command {
				Command::Create { class_id, .. } => self.insert(entry.index, class_id)?,
				Command::Leave => self.leave(entry.index),
				Command::Delete => self.remove(entry.index),
				Command::Update { .. } | Command::UpdateNoFields { .. } => {}
			}
		}
		Ok(())
	}
}

// Drop updates synthesized for entities that have left PVS; the client would apply them to the next entity in frame.
pub fn drop_out_of_pvs_updates(entries: &mut Vec<Entry>, classes: &EntityClasses) -> usize {
	if !classes.has_out_of_pvs() {
		return 0;
	}
	let before = entries.len();
	entries.retain(|entry| {
		!(matches!(entry.command, Command::Update { .. } | Command::UpdateNoFields { .. })
			&& classes.is_out_of_pvs(entry.index))
	});
	before - entries.len()
}

pub struct Decoded {
	pub entries: Vec<Entry>,
	pub field_bits: Vec<usize>,
	// Trailing bits after the last entry; holds padding (<8 bits) or pre-`non_transmitted_entities` delete tail.
	pub tail: Bits,
}

impl Decoded {
	pub fn padding(&self) -> Option<&Bits> {
		(self.tail.len() < 8).then_some(&self.tail)
	}
}

#[derive(Default)]
pub struct DecodeScratch {
	paths: Vec<Path>,
}

fn read_fields(
	reader: &mut BitReader<'_>,
	schema: &Schema,
	class_id: u32,
	scratch: &mut DecodeScratch,
) -> Result<Vec<FieldValue>> {
	path::decode_into(reader, &mut scratch.paths)?;
	if scratch.paths.is_empty() {
		return Ok(Vec::new());
	}

	let data = reader.data();
	let serializer = schema.serializer_of(class_id)?;
	let mut fields = Vec::with_capacity(scratch.paths.len());
	for &path in &scratch.paths {
		let decoder = schema.decoder_in(class_id, serializer, &path)?;
		let start = reader.position();
		decoder
			.skip(reader, &schema.qf)
			.with_context(|| format!("{} {path:?} {decoder:?}", schema.class_name(class_id)))?;
		fields.push(FieldValue {
			path,
			value: Bits::slice(data, start, reader.position()),
		});
	}
	Ok(fields)
}

pub fn decode_entity_data(
	schema: &Schema,
	classes: &mut EntityClasses,
	data: &[u8],
	updated_entries: i32,
	has_pvs_bits: bool,
) -> Result<Decoded> {
	let mut scratch = DecodeScratch::default();
	decode_entity_data_with_scratch(schema, classes, data, updated_entries, has_pvs_bits, &mut scratch)
}

pub fn decode_entity_data_with_scratch(
	schema: &Schema,
	classes: &mut EntityClasses,
	data: &[u8],
	updated_entries: i32,
	has_pvs_bits: bool,
	scratch: &mut DecodeScratch,
) -> Result<Decoded> {
	ensure!(updated_entries >= 0, "negative updated_entries {updated_entries}");
	let mut reader = BitReader::new(data);
	let mut entity_index = -1i32;
	let cap = (updated_entries as usize).min(data.len() * 8);
	let mut entries = Vec::with_capacity(cap);
	let mut field_bits = Vec::with_capacity(cap);

	for entry_num in 0..updated_entries {
		let delta = i32::try_from(reader.read_ubitvar()?)
			.ok()
			.and_then(|raw| raw.checked_add(1))
			.context("entity index overflow")?;
		entity_index = entity_index.checked_add(delta).context("entity index overflow")?;
		let ctx = || format!("entry {entry_num} (entity {entity_index})");

		let (command, section_bits) = match reader.read_bits(2)? {
			CMD_CREATE => {
				let class_id = reader.read_bits(schema.class_bits).with_context(ctx)?;
				let serial = reader.read_bits(SERIAL_BITS).with_context(ctx)?;
				let unknown = read_varint32(&mut reader).with_context(ctx)?;
				let start = reader.position();
				let fields = read_fields(&mut reader, schema, class_id, scratch).with_context(ctx)?;
				classes.insert(entity_index, class_id).with_context(ctx)?;
				(
					Command::Create {
						class_id,
						serial,
						unknown,
						fields,
					},
					reader.position() - start,
				)
			}
			CMD_UPDATE => {
				let pvs = if has_pvs_bits { Some(reader.read_bits(2)?) } else { None };
				if let Some(bits) = pvs
					&& bits & 1 != 0
				{
					(
						Command::UpdateNoFields {
							pvs_high_bit: bits & 0b10 != 0,
						},
						0,
					)
				} else {
					let class_id = classes
						.get(entity_index)
						.with_context(|| format!("{}: update of an unknown entity", ctx()))?;
					let start = reader.position();
					let fields = read_fields(&mut reader, schema, class_id, scratch).with_context(ctx)?;
					(
						Command::Update {
							pvs_high_bit: pvs.map(|bits| bits & 0b10 != 0),
							fields,
						},
						reader.position() - start,
					)
				}
			}
			CMD_LEAVE => {
				classes.leave(entity_index);
				(Command::Leave, 0)
			}
			_ => {
				classes.remove(entity_index);
				(Command::Delete, 0)
			}
		};

		entries.push(Entry {
			index: entity_index,
			command,
		});
		field_bits.push(section_bits);
	}

	let end = reader.position();
	let tail = Bits::slice(data, end, data.len() * 8);
	Ok(Decoded {
		entries,
		field_bits,
		tail,
	})
}

pub fn decode_fields(schema: &Schema, class_id: u32, data: &[u8]) -> Result<(Vec<FieldValue>, Bits)> {
	let mut reader = BitReader::new(data);
	let mut scratch = DecodeScratch::default();
	let fields = read_fields(&mut reader, schema, class_id, &mut scratch)?;
	let end = reader.position();
	let leftover = data.len() * 8 - end;
	ensure!(leftover < 8, "{leftover} bits left after field list");
	Ok((fields, Bits::slice(data, end, data.len() * 8)))
}

fn write_padding(writer: &mut BitWriter, padding: Option<&Bits>) {
	if let Some(pad) = padding
		&& (writer.bits_written() + pad.len()).is_multiple_of(8)
	{
		pad.write_to(writer);
	}
}

fn write_fields(writer: &mut BitWriter, fields: &[FieldValue]) -> Result<()> {
	path::encode(writer, fields.iter().map(|field| field.path))?;
	for field in fields {
		field.value.write_to(writer);
	}
	Ok(())
}

pub fn encode_fields(fields: &[FieldValue], padding: Option<&Bits>) -> Result<Vec<u8>> {
	let mut writer = BitWriter::new();
	write_fields(&mut writer, fields)?;
	write_padding(&mut writer, padding);
	Ok(writer.finish())
}

pub fn encode_entity_data(
	schema: &Schema,
	entries: &[Entry],
	has_pvs_bits: bool,
	padding: Option<&Bits>,
) -> Result<Vec<u8>> {
	let mut writer = write_entries(schema, entries, has_pvs_bits, None, 0)?;
	write_padding(&mut writer, padding);
	Ok(writer.finish())
}

pub fn encode_message_entities(
	schema: &Schema,
	payload: &[u8],
	entries: &[Entry],
	has_pvs_bits: bool,
	padding: Option<&Bits>,
	tail: &Bits,
) -> Result<(Vec<u8>, Vec<usize>)> {
	let mut field_bits = Vec::with_capacity(entries.len());
	let mut writer = write_entries(schema, entries, has_pvs_bits, Some(&mut field_bits), payload.len())?;
	if pb::get_bytes(payload, TAG_NON_TRANSMITTED_ENTITIES)?.is_some() {
		write_padding(&mut writer, padding);
	} else {
		tail.write_to(&mut writer);
	}
	Ok((writer.finish(), field_bits))
}

fn write_entries(
	schema: &Schema,
	entries: &[Entry],
	has_pvs_bits: bool,
	mut field_bits_out: Option<&mut Vec<usize>>,
	capacity_hint: usize,
) -> Result<BitWriter> {
	let mut writer = BitWriter::with_capacity(capacity_hint);
	let mut prev_index = -1i32;

	for entry in entries {
		ensure!(
			entry.index > prev_index,
			"entries out of order at entity {}",
			entry.index
		);
		let delta = u32::try_from(i64::from(entry.index) - i64::from(prev_index) - 1)
			.context("entity index delta out of range")?;
		writer.write_ubitvar(delta);
		prev_index = entry.index;

		let mut section_bits = 0;
		match &entry.command {
			Command::Create {
				class_id,
				serial,
				unknown,
				fields,
			} => {
				writer.write_bits(CMD_CREATE, 2);
				writer.write_bits(*class_id, schema.class_bits);
				writer.write_bits(*serial, SERIAL_BITS);
				writer.write_varint32(*unknown);
				let start = writer.bits_written();
				write_fields(&mut writer, fields)?;
				section_bits = writer.bits_written() - start;
			}
			Command::Update { pvs_high_bit, fields } => {
				writer.write_bits(CMD_UPDATE, 2);
				match (pvs_high_bit, has_pvs_bits) {
					(Some(high_bit), true) => writer.write_bits(u32::from(*high_bit) << 1, 2),
					(None, false) => {}
					_ => bail!("entity {}: PVS bits do not match message format", entry.index),
				}
				let start = writer.bits_written();
				write_fields(&mut writer, fields)?;
				section_bits = writer.bits_written() - start;
			}
			Command::UpdateNoFields { pvs_high_bit } => {
				ensure!(
					has_pvs_bits,
					"entity {}: PVS-only update in message without PVS bits",
					entry.index
				);
				writer.write_bits(CMD_UPDATE, 2);
				writer.write_bits((u32::from(*pvs_high_bit) << 1) | 1, 2);
			}
			Command::Leave => writer.write_bits(CMD_LEAVE, 2),
			Command::Delete => writer.write_bits(CMD_DELETE, 2),
		}

		if let Some(bits) = field_bits_out.as_deref_mut() {
			bits.push(section_bits);
		}
	}

	Ok(writer)
}

// Varint bit-lengths for entries that carry a field section (creates and updates with fields).
pub fn serialized_entities(entries: &[Entry], field_bits: &[usize]) -> Vec<u8> {
	assert_eq!(
		entries.len(),
		field_bits.len(),
		"entries and field_bits length mismatch"
	);
	let mut out = Vec::new();
	for (entry, &bits) in entries.iter().zip(field_bits) {
		if matches!(entry.command, Command::Create { .. } | Command::Update { .. }) {
			pb::write_varint(&mut out, bits as u64);
		}
	}
	out
}
