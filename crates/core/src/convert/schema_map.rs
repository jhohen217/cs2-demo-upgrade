use crate::codec::fieldtype;
use crate::codec::{Decoder, FieldValue, Path, QfEncoder, QuantizedFloat, Schema, Value};
use crate::convert::field_ops::{self, FieldEditor};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

// Fx hash for hot per-field `(class_id, Path)` plan cache lookups.
#[derive(Default, Clone, Copy)]
pub(crate) struct FxHasher(u64);

impl FxHasher {
	const MULTIPLIER: u64 = 0x517c_c1b7_2722_0a95;

	fn mix(&mut self, word: u64) {
		self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::MULTIPLIER);
	}
}

impl Hasher for FxHasher {
	fn write(&mut self, bytes: &[u8]) {
		let (chunks, tail) = bytes.as_chunks::<8>();
		for chunk in chunks {
			self.mix(u64::from_le_bytes(*chunk));
		}
		if !tail.is_empty() {
			let mut padded = [0u8; 8];
			padded[..tail.len()].copy_from_slice(tail);
			self.mix(u64::from_le_bytes(padded));
		}
	}

	fn write_u8(&mut self, v: u8) {
		self.mix(u64::from(v));
	}

	fn write_u32(&mut self, v: u32) {
		self.mix(u64::from(v));
	}

	fn write_i32(&mut self, v: i32) {
		self.mix(v as u32 as u64);
	}

	fn write_u64(&mut self, v: u64) {
		self.mix(v);
	}

	fn write_usize(&mut self, v: usize) {
		self.mix(v as u64);
	}

	fn finish(&self) -> u64 {
		self.0
	}
}

pub(crate) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerKind {
	Value,
	Pointer,
	Vector,
	Array(usize),
}

struct NamedField {
	key: String,
	encoding_signature: String,
	var_type: String,
	nested_serializer: Option<String>,
	kind: ContainerKind,
	bit_count: Option<i32>,
	low: Option<f32>,
	high: Option<f32>,
	encode_flags: Option<i32>,
}

fn classify_container(var_type: &str, has_serializer: bool) -> ContainerKind {
	let Ok(parsed) = fieldtype::parse(var_type) else {
		return ContainerKind::Value;
	};
	if parsed.is_pointer {
		ContainerKind::Pointer
	} else if has_serializer || matches!(parsed.base.as_str(), "CUtlVector" | "CNetworkUtlVectorBase") {
		ContainerKind::Vector
	} else if let (Some(len), false) = (parsed.array_len.filter(|&n| n > 0), parsed.base == "char") {
		ContainerKind::Array(len)
	} else {
		ContainerKind::Value
	}
}

fn serializer_base_name(versioned: &str) -> &str {
	versioned.rsplit_once('@').map_or(versioned, |(name, _)| name)
}

// Versioned serializer tree for a single demo schema; supports path lookup, class resolution, and diagnostics.
pub struct NamedSchema {
	classes_by_id: BTreeMap<i32, String>,
	serializers: BTreeMap<String, Vec<NamedField>>,
	field_index: HashMap<String, HashMap<String, usize>>,
	class_serializer: HashMap<i32, String>,
	class_by_name: HashMap<String, (i32, String)>,
}

impl NamedSchema {
	pub fn from_schema(schema: &Schema) -> Result<Self> {
		let symbol = |idx: Option<i32>| -> String {
			idx.and_then(|i| usize::try_from(i).ok())
				.and_then(|i| schema.symbols.get(i))
				.cloned()
				.unwrap_or_default()
		};

		let mut serializers = BTreeMap::new();
		for raw_ser in &schema.raw_serializers {
			let ser_key = format!("{}@{}", symbol(raw_ser.name_sym), raw_ser.version.unwrap_or(0));
			let mut fields = Vec::with_capacity(raw_ser.field_indices.len());

			for &field_idx in &raw_ser.field_indices {
				let raw = &schema
					.flat
					.get(field_idx as usize)
					.with_context(|| format!("{ser_key}: field index {field_idx} out of range"))?
					.raw;

				let send_node = symbol(raw.send_node_sym);
				let var_name = symbol(raw.var_name_sym);
				let var_type = symbol(raw.var_type_sym);
				let nested_serializer = raw
					.serializer_sym
					.map(|_| format!("{}@{}", symbol(raw.serializer_sym), raw.serializer_version.unwrap_or(0)));

				let mut sig = var_type.clone();
				if raw.encoder_sym.is_some() {
					sig += &format!(" enc={}", symbol(raw.encoder_sym));
				}
				if let Some(bits) = raw.bit_count {
					sig += &format!(" bits={bits}");
				}
				if raw.low.is_some() || raw.high.is_some() {
					sig += &format!(" range={:?}..{:?}", raw.low, raw.high);
				}
				if let Some(flags) = raw.flags {
					sig += &format!(" flags={flags}");
				}
				if let Some(ref ser) = nested_serializer {
					sig += &format!(" ser={ser}");
				}
				if raw.var_serializer_sym.is_some() {
					sig += &format!(" varser={}", symbol(raw.var_serializer_sym));
				}
				for &(poly_sym, poly_ver) in &raw.polymorphic {
					sig += &format!(" poly={}@{}", symbol(poly_sym), poly_ver.unwrap_or(0));
				}

				let key = if send_node.is_empty() {
					var_name
				} else {
					format!("{send_node}/{var_name}")
				};
				let kind = classify_container(&var_type, nested_serializer.is_some());
				fields.push(NamedField {
					key,
					encoding_signature: sig,
					var_type,
					nested_serializer,
					kind,
					bit_count: raw.bit_count,
					low: raw.low,
					high: raw.high,
					encode_flags: raw.flags,
				});
			}

			serializers.insert(ser_key, fields);
		}

		// Each network class binds to the highest-versioned serializer sharing its name.
		let mut latest_serializer: HashMap<&str, (&str, i32)> = HashMap::new();
		for key in serializers.keys() {
			let (name, ver_str) = key.rsplit_once('@').unwrap_or((key, "0"));
			let ver: i32 = ver_str.parse().unwrap_or(0);
			if latest_serializer.get(name).is_none_or(|&(_, prev)| ver > prev) {
				latest_serializer.insert(name, (key.as_str(), ver));
			}
		}

		let classes_by_id: BTreeMap<i32, String> = schema
			.raw_classes
			.iter()
			.map(|c| (c.id.unwrap_or(-1), c.network_name.clone().unwrap_or_default()))
			.collect();

		let mut class_serializer = HashMap::new();
		let mut class_by_name = HashMap::new();
		for (&id, name) in &classes_by_id {
			if let Some(&(ser_key, _)) = latest_serializer.get(name.as_str()) {
				class_serializer.insert(id, ser_key.to_string());
				class_by_name.insert(name.clone(), (id, ser_key.to_string()));
			}
		}

		let field_index = serializers
			.iter()
			.map(|(ser_key, fields)| {
				let by_key = fields.iter().enumerate().map(|(idx, f)| (f.key.clone(), idx)).collect();
				(ser_key.clone(), by_key)
			})
			.collect();

		Ok(Self {
			classes_by_id,
			serializers,
			field_index,
			class_serializer,
			class_by_name,
		})
	}

	pub fn classes(&self) -> impl Iterator<Item = (u32, &str)> {
		self.classes_by_id.iter().map(|(&id, name)| (id as u32, name.as_str()))
	}

	pub fn class_id(&self, network_name: &str) -> Option<u32> {
		self.class_by_name.get(network_name).map(|&(id, _)| id as u32)
	}

	pub fn find_path(&self, class_id: u32, keys: &[&str]) -> Option<Path> {
		let mut ser = self.class_serializer.get(&(class_id as i32))?.as_str();
		let mut indices = Vec::with_capacity(keys.len());
		for (step, &key) in keys.iter().enumerate() {
			let idx = *self.field_index.get(ser)?.get(key)?;
			indices.push(idx as i32);
			if step + 1 < keys.len() {
				ser = self.serializers.get(ser)?[idx].nested_serializer.as_deref()?;
			}
		}
		Some(Path::from_slice(&indices))
	}

	pub fn describe_path(&self, class_id: u32, path: &Path) -> String {
		let mut out = self
			.classes_by_id
			.get(&(class_id as i32))
			.cloned()
			.unwrap_or_else(|| format!("class{class_id}"));
		let Some(mut ser) = self.class_serializer.get(&(class_id as i32)).map(String::as_str) else {
			return out;
		};
		let mut rest = path.as_slice();
		while let Some((&idx, tail)) = rest.split_first() {
			let Some(field) = self.serializers.get(ser).and_then(|fs| fs.get(idx as usize)) else {
				out += &format!(".?{idx}");
				break;
			};
			out.push('.');
			out.push_str(&field.key);
			rest = tail;
			if matches!(field.kind, ContainerKind::Vector | ContainerKind::Array(_)) && !rest.is_empty() {
				out.push_str("[]");
				rest = &rest[1..];
			}
			match field.nested_serializer.as_deref() {
				Some(next) if !rest.is_empty() => ser = next,
				_ => break,
			}
		}
		out
	}

	pub fn leaf_var_name(&self, class_id: u32, path: &Path) -> Option<&str> {
		let field = self.leaf_field(class_id, path)?;
		Some(field.key.rsplit_once('/').map_or(field.key.as_str(), |(_, var)| var))
	}

	fn leaf_field(&self, class_id: u32, path: &Path) -> Option<&NamedField> {
		let mut ser = self.class_serializer.get(&(class_id as i32))?.as_str();
		let mut rest = path.as_slice();
		loop {
			let (&idx, tail) = rest.split_first()?;
			let field = self.serializers.get(ser)?.get(idx as usize)?;
			rest = tail;
			if matches!(field.kind, ContainerKind::Vector | ContainerKind::Array(_)) && !rest.is_empty() {
				rest = &rest[1..];
			}
			if rest.is_empty() {
				return Some(field);
			}
			ser = field.nested_serializer.as_deref()?;
		}
	}
}

#[derive(Default, Debug)]
pub struct MappingStats {
	pub fields_copied: u64,
	pub fields_requantised: u64,
	pub fields_dropped: u64,
	pub resources_remapped: u64,
}

#[derive(Clone, Copy)]
enum FieldPlan {
	Drop,
	Copy(Path),
	RemapResource(Path),
	Requantise {
		target_path: Path,
		source_decoder: Decoder,
		encoder_idx: usize,
	},
}

pub const PAWN_CLASS_NAME: &str = "CCSPlayerPawn";

#[derive(Clone, Copy, Default)]
pub struct SchemaRules {
	/// Serializer-scoped renames: `(serializer_base, old_key, new_key)`, applied when `old_key` is absent in target.
	pub renames: &'static [(&'static str, &'static str, &'static str)],
	/// Serializer-scoped moves into nested pointer serializers: `(serializer_base, old_key, new_key_path)`.
	pub moves: &'static [(&'static str, &'static str, &'static [&'static str])],
	/// Post-walk top-level key copies preserving original slot if needed (pre-14089 light probe).
	pub top_level_copies: &'static [(&'static str, &'static str)],
}

enum ResolvedLeaf {
	SameEncoding,
	ChangedEncoding,
}

// Translates entity classes and field lists from a source schema onto a target schema,
// caching plans per `(source_class, Path)` and applying resource remaps, renames, and moves.
pub struct SchemaMapper<'a> {
	source_schema: &'a Schema,
	target_schema: &'a Schema,
	source_named: &'a NamedSchema,
	target_named: &'a NamedSchema,
	resource_remap: FastMap<u64, u64>,
	rules: SchemaRules,
	class_id_table: Vec<Option<u32>>,
	plan_cache: FastMap<(u32, Path), usize>,
	plans: Vec<FieldPlan>,
	rename_cache: FastMap<u32, Vec<(Path, Path)>>,
	qf_encoders: Vec<QfEncoder>,
	qf_encoder_cache: HashMap<(u32, i32, u32, u32), usize>,
	pub stats: MappingStats,
}

impl<'a> SchemaMapper<'a> {
	pub fn new(
		source_schema: &'a Schema,
		target_schema: &'a Schema,
		source_named: &'a NamedSchema,
		target_named: &'a NamedSchema,
		resource_remap: BTreeMap<u64, u64>,
		rules: SchemaRules,
	) -> Self {
		let max_class = source_named.classes_by_id.keys().copied().max().unwrap_or(0).max(0) as usize;
		let mut class_id_table = vec![None; max_class + 1];
		for (&old_id, name) in &source_named.classes_by_id {
			if let Ok(slot) = usize::try_from(old_id)
				&& let Some(&(new_id, _)) = target_named.class_by_name.get(name)
			{
				class_id_table[slot] = Some(new_id as u32);
			}
		}

		Self {
			source_schema,
			target_schema,
			source_named,
			target_named,
			resource_remap: resource_remap.into_iter().collect(),
			rules,
			class_id_table,
			plan_cache: FastMap::default(),
			plans: Vec::new(),
			rename_cache: FastMap::default(),
			qf_encoders: Vec::new(),
			qf_encoder_cache: HashMap::new(),
			stats: MappingStats::default(),
		}
	}

	pub fn map_class_opt(&self, source_class: u32) -> Option<u32> {
		self.class_id_table.get(source_class as usize).copied().flatten()
	}

	pub fn map_class(&self, source_class: u32) -> Result<u32> {
		self.map_class_opt(source_class).with_context(|| {
			format!(
				"class {} has no counterpart",
				self.source_schema.class_name(source_class)
			)
		})
	}

	pub fn map_fields(&mut self, source_class: u32, fields: &[FieldValue]) -> Result<(u32, Vec<FieldValue>)> {
		let mut owned = fields.to_vec();
		let target_class = self.map_fields_in_place(source_class, &mut owned)?;
		Ok((target_class, owned))
	}

	pub fn map_fields_in_place(&mut self, source_class: u32, fields: &mut Vec<FieldValue>) -> Result<u32> {
		let target_class = self.map_class(source_class)?;
		let mut top_copy_vals: Vec<(Path, crate::codec::Bits)> = Vec::new();
		if !self.rules.top_level_copies.is_empty() {
			let copies = self.top_level_copies_for(source_class, target_class);
			if !copies.is_empty() {
				for &(from_path, to_path) in copies {
					if let Some(fv) = fields.iter().find(|f| f.path == from_path) {
						top_copy_vals.push((to_path, fv.value.clone()));
					}
				}
			}
		}

		let mut write = 0usize;
		let mut is_sorted = true;
		let len = fields.len();
		for read in 0..len {
			let plan_idx = self.plan_for(source_class, &fields[read].path)?;
			match self.plans[plan_idx] {
				FieldPlan::Drop => {
					self.stats.fields_dropped += 1;
					continue;
				}
				FieldPlan::Copy(target_path) => {
					self.stats.fields_copied += 1;
					fields[read].path = target_path;
				}
				FieldPlan::RemapResource(target_path) => {
					self.stats.fields_copied += 1;
					if let Some(&new_id) = self
						.resource_remap
						.get(&field_ops::read_resource_id(&fields[read].value))
					{
						self.stats.resources_remapped += 1;
						fields[read].value = crate::codec::Bits::varint(new_id);
					}
					fields[read].path = target_path;
				}
				FieldPlan::Requantise {
					target_path,
					source_decoder,
					encoder_idx,
				} => {
					let value = match source_decoder.decode(&mut fields[read].value.reader(), &self.source_schema.qf)? {
						Value::F32(v) => v,
						other => bail!(
							"{}: re-quantising non-float value {other:?}",
							self.source_named.describe_path(source_class, &fields[read].path)
						),
					};
					self.stats.fields_requantised += 1;
					fields[read].path = target_path;
					fields[read].value = self.qf_encoders[encoder_idx].encode(value).clone();
				}
			}
			if write != read {
				fields.swap(write, read);
			}
			if write > 0 && fields[write - 1].path >= fields[write].path {
				is_sorted = false;
			}
			write += 1;
		}
		fields.truncate(write);

		if !is_sorted {
			fields.sort_unstable_by_key(|a| a.path);
			ensure!(
				fields.windows(2).all(|pair| pair[0].path != pair[1].path),
				"two source fields mapped to the same target path"
			);
		}

		if !top_copy_vals.is_empty() {
			let mut editor = FieldEditor::new(fields);
			for (to_path, value) in top_copy_vals {
				editor.upsert(to_path, value);
			}
		}

		Ok(target_class)
	}

	fn top_level_copies_for(&mut self, source_class: u32, target_class: u32) -> &[(Path, Path)] {
		let source_named = self.source_named;
		let target_named = self.target_named;
		let copies = self.rules.top_level_copies;
		self.rename_cache.entry(source_class).or_insert_with(|| {
			copies
				.iter()
				.filter_map(|&(from_key, to_key)| {
					Some((
						source_named.find_path(source_class, &[from_key])?,
						target_named.find_path(target_class, &[to_key])?,
					))
				})
				.collect()
		})
	}

	pub fn is_new(&self, target_class: u32, target_path: &Path) -> bool {
		let Some(name) = self.target_named.classes_by_id.get(&(target_class as i32)) else {
			return true;
		};
		let Some(mut target_ser) = self
			.target_named
			.class_serializer
			.get(&(target_class as i32))
			.map(String::as_str)
		else {
			return true;
		};
		let Some(&(source_class_i32, _)) = self.source_named.class_by_name.get(name) else {
			return true;
		};
		let Some(source_top_ser) = self
			.source_named
			.class_serializer
			.get(&source_class_i32)
			.map(String::as_str)
		else {
			return true;
		};

		let mut keys = Vec::new();
		let mut rest = target_path.as_slice();
		while let Some((&idx, tail)) = rest.split_first() {
			let Some(field) = self
				.target_named
				.serializers
				.get(target_ser)
				.and_then(|fs| fs.get(idx as usize))
			else {
				return true;
			};
			keys.push(field.key.as_str());
			rest = tail;
			if matches!(field.kind, ContainerKind::Vector | ContainerKind::Array(_)) && !rest.is_empty() {
				rest = &rest[1..];
			}
			if rest.is_empty() {
				break;
			}
			let Some(next) = field.nested_serializer.as_deref() else {
				return true;
			};
			target_ser = next;
		}

		let source_base = serializer_base_name(source_top_ser);
		if self
			.rules
			.moves
			.iter()
			.any(|&(ser, _, to)| ser == source_base && to == keys.as_slice())
		{
			return false;
		}

		let mut source_ser = source_top_ser;
		for (step, &key) in keys.iter().enumerate() {
			let Some(fields) = self.source_named.serializers.get(source_ser) else {
				return true;
			};
			let found = fields
				.iter()
				.find(|f| f.key == key || self.renamed_key(source_ser, &f.key) == Some(key));
			let Some(field) = found else {
				return true;
			};
			if step + 1 == keys.len() {
				return false;
			}
			let Some(next) = field.nested_serializer.as_deref() else {
				return true;
			};
			source_ser = next;
		}
		true
	}

	pub fn vector_container_prefix(&self, target_class: u32, target_path: &Path) -> Option<Path> {
		let mut ser = self.target_named.class_serializer.get(&(target_class as i32))?.as_str();
		let slice = target_path.as_slice();
		let mut taken = 0;
		let mut rest = slice;
		while let Some((&idx, tail)) = rest.split_first() {
			let field = self.target_named.serializers.get(ser)?.get(idx as usize)?;
			taken += 1;
			if matches!(field.kind, ContainerKind::Vector | ContainerKind::Array(_)) {
				return Some(Path::from_slice(&slice[..taken]));
			}
			rest = tail;
			if rest.is_empty() {
				break;
			}
			ser = field.nested_serializer.as_deref()?;
		}
		None
	}

	fn renamed_key(&self, ser: &str, key: &str) -> Option<&'static str> {
		let base = serializer_base_name(ser);
		self.rules
			.renames
			.iter()
			.find(|&&(s, old, _)| s == base && old == key)
			.map(|&(_, _, new)| new)
	}

	fn moved_keys(&self, ser: &str, key: &str) -> Option<&'static [&'static str]> {
		let base = serializer_base_name(ser);
		self.rules
			.moves
			.iter()
			.find(|&&(s, old, _)| s == base && old == key)
			.map(|&(_, _, new_path)| new_path)
	}

	fn get_or_build_qf_encoder(&mut self, field: &NamedField) -> Result<usize> {
		let bit_count = field.bit_count.unwrap_or(0) as u32;
		let key = (
			bit_count,
			field.encode_flags.unwrap_or(0),
			field.low.unwrap_or(0.0).to_bits(),
			field.high.unwrap_or(1.0).to_bits(),
		);
		if let Some(&idx) = self.qf_encoder_cache.get(&key) {
			return Ok(idx);
		}
		let spec = QuantizedFloat::for_encode(bit_count, field.encode_flags, field.low, field.high);
		let encoder = QfEncoder::new(&spec)?;
		let idx = self.qf_encoders.len();
		self.qf_encoders.push(encoder);
		self.qf_encoder_cache.insert(key, idx);
		Ok(idx)
	}

	#[inline]
	fn plan_for(&mut self, source_class: u32, path: &Path) -> Result<usize> {
		if let Some(&idx) = self.plan_cache.get(&(source_class, *path)) {
			return Ok(idx);
		}
		let plan = self.build_plan(source_class, path)?;
		let idx = self.plans.len();
		self.plans.push(plan);
		self.plan_cache.insert((source_class, *path), idx);
		Ok(idx)
	}

	fn build_plan(&mut self, source_class: u32, path: &Path) -> Result<FieldPlan> {
		let Some(name) = self.source_named.classes_by_id.get(&(source_class as i32)) else {
			return Ok(FieldPlan::Drop);
		};
		let (Some(source_ser), Some(&(target_class_i32, ref target_ser))) = (
			self.source_named.class_serializer.get(&(source_class as i32)),
			self.target_named.class_by_name.get(name),
		) else {
			return Ok(FieldPlan::Drop);
		};

		let mut target_indices = Vec::with_capacity(path.as_slice().len());
		let resolved = match self.walk_path(source_ser, target_ser, path.as_slice(), &mut target_indices) {
			Ok(leaf) => leaf,
			Err(_) => return Ok(FieldPlan::Drop),
		};

		let target_path = Path::from_slice(&target_indices);
		let target_class = target_class_i32 as u32;
		match resolved {
			ResolvedLeaf::SameEncoding => {
				let is_resource_handle = self
					.target_named
					.leaf_field(target_class, &target_path)
					.is_some_and(|f| f.var_type.starts_with("CStrongHandle"));
				if is_resource_handle && !self.resource_remap.is_empty() {
					Ok(FieldPlan::RemapResource(target_path))
				} else {
					Ok(FieldPlan::Copy(target_path))
				}
			}
			ResolvedLeaf::ChangedEncoding => {
				let source_decoder = self.source_schema.decoder(source_class, path)?;
				let target_decoder = self.target_schema.decoder(target_class, &target_path)?;
				match target_decoder {
					Decoder::QuantizedFloat(_) => {
						let target_field = self
							.target_named
							.leaf_field(target_class, &target_path)
							.context("missing target leaf field")?;
						let encoder_idx = self.get_or_build_qf_encoder(target_field)?;
						Ok(FieldPlan::Requantise {
							target_path,
							source_decoder,
							encoder_idx,
						})
					}
					d if d == source_decoder => Ok(FieldPlan::Copy(target_path)),
					_ => Ok(FieldPlan::Drop),
				}
			}
		}
	}

	fn walk_path(
		&self,
		source_ser: &str,
		target_ser: &str,
		path: &[i32],
		out: &mut Vec<i32>,
	) -> Result<ResolvedLeaf, String> {
		let source_fields = self
			.source_named
			.serializers
			.get(source_ser)
			.ok_or_else(|| format!("serializer {source_ser} missing"))?;
		let target_fields = self
			.target_named
			.serializers
			.get(target_ser)
			.ok_or_else(|| format!("serializer {target_ser} missing"))?;
		let old_field = source_fields
			.get(path[0] as usize)
			.ok_or_else(|| format!("{source_ser}: index {} out of range", path[0]))?;
		let target_index = self.target_named.field_index.get(target_ser);

		if old_field.kind == ContainerKind::Value
			&& path.len() == 1
			&& target_index.is_none_or(|m| !m.contains_key(&old_field.key))
			&& let Some(keys) = self.moved_keys(source_ser, &old_field.key)
		{
			return self.walk_moved(target_ser, keys, old_field, out);
		}

		let new_idx = *target_index
			.and_then(|idx_map| {
				idx_map.get(&old_field.key).or_else(|| {
					self.renamed_key(source_ser, &old_field.key)
						.and_then(|k| idx_map.get(k))
				})
			})
			.ok_or_else(|| format!("{}: {} removed", serializer_base_name(source_ser), old_field.key))?;
		let new_field = &target_fields[new_idx];
		out.push(new_idx as i32);

		let kinds_compatible = matches!(
			(old_field.kind, new_field.kind),
			(ContainerKind::Array(_), ContainerKind::Array(_))
		) || old_field.kind == new_field.kind;
		if !kinds_compatible {
			return Err(format!(
				"{}: {} changed kind {:?} -> {:?}",
				serializer_base_name(source_ser),
				old_field.key,
				old_field.kind,
				new_field.kind
			));
		}

		let compare_encoding = |a: &NamedField, b: &NamedField| {
			if a.encoding_signature == b.encoding_signature {
				ResolvedLeaf::SameEncoding
			} else {
				ResolvedLeaf::ChangedEncoding
			}
		};
		fn nested(f: &NamedField) -> Result<&str, String> {
			f.nested_serializer
				.as_deref()
				.ok_or_else(|| format!("{} has no serializer", f.key))
		}

		let rest = &path[1..];
		match old_field.kind {
			ContainerKind::Value => Ok(compare_encoding(old_field, new_field)),
			ContainerKind::Pointer => match rest {
				[] => Ok(ResolvedLeaf::SameEncoding),
				_ => self.walk_path(nested(old_field)?, nested(new_field)?, rest, out),
			},
			ContainerKind::Vector | ContainerKind::Array(_) => {
				let Some((&elem_idx, deeper)) = rest.split_first() else {
					return Ok(ResolvedLeaf::SameEncoding);
				};
				if let ContainerKind::Array(limit) = new_field.kind
					&& elem_idx as usize >= limit
				{
					return Err(format!(
						"{}: {} element {elem_idx} beyond new length {limit}",
						serializer_base_name(source_ser),
						old_field.key
					));
				}
				out.push(elem_idx);
				match (deeper, &old_field.nested_serializer) {
					([], None) => Ok(compare_encoding(old_field, new_field)),
					([], Some(_)) => Ok(ResolvedLeaf::SameEncoding),
					(_, Some(_)) => self.walk_path(nested(old_field)?, nested(new_field)?, deeper, out),
					(_, None) => Err(format!(
						"{}: {} path continues past value element",
						serializer_base_name(source_ser),
						old_field.key
					)),
				}
			}
		}
	}

	fn walk_moved(
		&self,
		mut target_ser: &'a str,
		keys: &[&str],
		old_field: &NamedField,
		out: &mut Vec<i32>,
	) -> Result<ResolvedLeaf, String> {
		for (step, &key) in keys.iter().enumerate() {
			let idx = *self
				.target_named
				.field_index
				.get(target_ser)
				.and_then(|m| m.get(key))
				.ok_or_else(|| format!("{}: moved target {key} missing", serializer_base_name(target_ser)))?;
			let target_field = &self
				.target_named
				.serializers
				.get(target_ser)
				.ok_or_else(|| format!("serializer {target_ser} missing"))?[idx];
			out.push(idx as i32);
			if step + 1 == keys.len() {
				if target_field.kind != ContainerKind::Value {
					return Err(format!(
						"{}: moved target {key} is {:?}",
						serializer_base_name(target_ser),
						target_field.kind
					));
				}
				return Ok(if old_field.encoding_signature == target_field.encoding_signature {
					ResolvedLeaf::SameEncoding
				} else {
					ResolvedLeaf::ChangedEncoding
				});
			}
			target_ser = target_field
				.nested_serializer
				.as_deref()
				.ok_or_else(|| format!("{key} has no nested serializer"))?;
		}
		Err(format!("{}: empty move rule", old_field.key))
	}
}
