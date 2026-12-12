use crate::assets::ag2::WORLDMODEL_RESOURCE_COUNT;
use crate::codec::{Bits, FieldValue, Path};
use crate::convert::schema_map::{NamedSchema, PAWN_CLASS_NAME};
use crate::demo::bits::{BitReader, BitWriter};
use anyhow::{Context, Result, bail, ensure};

pub(super) const MAX_RECIPE_SLOTS: usize = 16;
pub(super) const MAX_RECIPE_TASKS: usize = 63;
const MAX_BONE_MASK_NODES: usize = 31;
const MAX_BONE_MASK_ID: u8 = 11;
const NDEPS: [usize; 16] = [1, 0, 1, 0, 1, 1, 0, 2, 2, 2, 2, 1, 1, 0, 1, 1];

const TASK_CACHED_POSE_WRITE: u8 = 0;
const TASK_SAMPLE: u8 = 1;
const TASK_REF_POSE: u8 = 3;
const TASK_SNAP_WEAPON: u8 = 5;
const TASK_CACHED_POSE_READ: u8 = 6;
const TASK_ZERO_POSE: u8 = 13;
const TASK_AIM_CS: u8 = 14;
const TASK_FOOT_IK: u8 = 15;

const MASK_OP_NAMED: u32 = 0;
const MASK_OP_CONSTANT: u32 = 1;
const MASK_OP_BLEND: u32 = 2;

#[inline]
fn bit_width(n: usize) -> u32 {
	debug_assert!(n >= 1);
	usize::BITS - n.leading_zeros()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BoneMaskNode {
	NamedMask(u8),
	Constant(u8),
	Blend { a: u8, b: u8, weight: u8 },
}

#[derive(Clone, Debug)]
enum MaskStorage {
	Single(BoneMaskNode),
	Heap(Box<[BoneMaskNode]>),
}

#[derive(Clone, Debug)]
pub(super) struct BoneMaskDag {
	storage: MaskStorage,
}

impl PartialEq for BoneMaskDag {
	fn eq(&self, other: &Self) -> bool {
		self.as_slice() == other.as_slice()
	}
}

impl Eq for BoneMaskDag {}

impl BoneMaskDag {
	#[inline]
	fn as_slice(&self) -> &[BoneMaskNode] {
		match &self.storage {
			MaskStorage::Single(node) => std::slice::from_ref(node),
			MaskStorage::Heap(nodes) => nodes,
		}
	}

	fn from_slice(src: &[BoneMaskNode]) -> Self {
		if src.len() == 1 {
			Self {
				storage: MaskStorage::Single(src[0]),
			}
		} else {
			Self {
				storage: MaskStorage::Heap(src.to_vec().into_boxed_slice()),
			}
		}
	}

	fn from_nodes(nodes: Vec<BoneMaskNode>) -> Result<Self> {
		ensure!(
			(1..=MAX_BONE_MASK_NODES).contains(&nodes.len()),
			"bone mask node count {} out of range 1..={MAX_BONE_MASK_NODES}",
			nodes.len()
		);
		for (idx, &node) in nodes.iter().enumerate() {
			match node {
				BoneMaskNode::NamedMask(id) => {
					ensure!(id <= MAX_BONE_MASK_ID, "bone mask id {id} exceeds {MAX_BONE_MASK_ID}");
				}
				BoneMaskNode::Constant(_) => {}
				BoneMaskNode::Blend { a, b, .. } => {
					ensure!(
						a != b && usize::from(a) < idx && usize::from(b) < idx,
						"bone mask blend ({a}, {b}) at node {idx} is invalid"
					);
				}
			}
		}
		Ok(Self::from_slice(&nodes))
	}

	#[inline]
	pub(super) fn named(mask_id: u8) -> Result<Self> {
		ensure!(
			mask_id <= MAX_BONE_MASK_ID,
			"bone mask id {mask_id} exceeds {MAX_BONE_MASK_ID}"
		);
		Ok(Self {
			storage: MaskStorage::Single(BoneMaskNode::NamedMask(mask_id)),
		})
	}

	#[inline]
	pub(super) fn constant(value: u8) -> Self {
		Self {
			storage: MaskStorage::Single(BoneMaskNode::Constant(value)),
		}
	}

	pub(super) fn blend(a: &Self, b: &Self, weight: u8) -> Result<Self> {
		if weight == 0 || a == b {
			return Ok(a.clone());
		}
		if weight == 255 {
			return Ok(b.clone());
		}

		let a_nodes = a.as_slice();
		let b_nodes = b.as_slice();
		let mut out = [BoneMaskNode::Constant(0); MAX_BONE_MASK_NODES];
		let mut out_len = 0usize;
		let root_a = push_tree_subdag(&mut out, &mut out_len, a_nodes)?;
		let root_b = push_tree_subdag(&mut out, &mut out_len, b_nodes)?;
		ensure!(
			out_len < MAX_BONE_MASK_NODES,
			"bone mask DAG exceeds {MAX_BONE_MASK_NODES} nodes"
		);
		out[out_len] = BoneMaskNode::Blend {
			a: root_a,
			b: root_b,
			weight,
		};
		out_len += 1;
		Ok(Self::from_slice(&out[..out_len]))
	}

	fn encode(&self, writer: &mut BitWriter) -> Result<()> {
		let nodes = self.as_slice();
		let m = nodes.len();
		ensure!(
			(1..=MAX_BONE_MASK_NODES).contains(&m),
			"bone mask node count {m} out of range 1..={MAX_BONE_MASK_NODES}"
		);
		let mk = bit_width(m);
		writer.write_bits(m as u32, 5);
		for (idx, &node) in nodes.iter().enumerate() {
			match node {
				BoneMaskNode::NamedMask(id) => {
					ensure!(id <= MAX_BONE_MASK_ID, "bone mask id {id} exceeds {MAX_BONE_MASK_ID}");
					writer.write_bits(MASK_OP_NAMED, 3);
					writer.write_bits(u32::from(id), 4);
				}
				BoneMaskNode::Constant(val) => {
					writer.write_bits(MASK_OP_CONSTANT, 3);
					writer.write_bits(u32::from(val), 8);
				}
				BoneMaskNode::Blend { a, b, weight } => {
					ensure!(
						a != b && usize::from(a) < idx && usize::from(b) < idx,
						"bone mask blend ({a}, {b}) at node {idx} is invalid"
					);
					writer.write_bits(MASK_OP_BLEND, 3);
					writer.write_bits(u32::from(a), mk);
					writer.write_bits(u32::from(b), mk);
					writer.write_bits(u32::from(weight), 8);
				}
			}
		}
		Ok(())
	}
}

// CS2's `CNmBoneMaskTaskList::GenerateBoneMask()` blends `b` into `a`'s buffer in place,
// so every mask node must be consumed at most once (strict tree, no shared DAG refs).
fn push_tree_subdag(
	out: &mut [BoneMaskNode; MAX_BONE_MASK_NODES],
	out_len: &mut usize,
	src: &[BoneMaskNode],
) -> Result<u8> {
	ensure!(
		(1..=MAX_BONE_MASK_NODES).contains(&src.len()),
		"bone mask node count {} out of range",
		src.len()
	);
	let mut remap = [0u8; MAX_BONE_MASK_NODES];
	for (idx, &node) in src.iter().enumerate() {
		let resolved = match node {
			BoneMaskNode::NamedMask(id) => {
				ensure!(id <= MAX_BONE_MASK_ID, "bone mask id {id} exceeds {MAX_BONE_MASK_ID}");
				node
			}
			BoneMaskNode::Constant(_) => node,
			BoneMaskNode::Blend { a, b, weight } => {
				ensure!(
					a != b && usize::from(a) < idx && usize::from(b) < idx,
					"bone mask blend ({a}, {b}) at node {idx} is invalid"
				);
				let ra = remap[usize::from(a)];
				let rb = remap[usize::from(b)];
				if weight == 0 || ra == rb {
					remap[idx] = ra;
					continue;
				}
				if weight == 255 {
					remap[idx] = rb;
					continue;
				}
				BoneMaskNode::Blend { a: ra, b: rb, weight }
			}
		};
		ensure!(
			*out_len < MAX_BONE_MASK_NODES,
			"bone mask DAG exceeds {MAX_BONE_MASK_NODES} nodes"
		);
		let pos = *out_len;
		out[pos] = resolved;
		*out_len += 1;
		remap[idx] = pos as u8;
	}
	Ok(remap[src.len() - 1])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(super) enum BlendKind {
	Blend = 7,
	Additive = 8,
	Overlay = 9,
	ModelSpace = 10,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct AimCsParams {
	pub(super) yaw_deg: f32,
	pub(super) pitch_deg: f32,
	pub(super) hand_ik_weight: u8,
	pub(super) action_blend_weight: u8,
	pub(super) crouch_weight: u8,
	pub(super) weapon_drop: u8,
	pub(super) weapon_category: u8,
	pub(super) weapon_subtype: u8,
}

impl AimCsParams {
	fn validate(&self) -> Result<()> {
		ensure!(
			self.yaw_deg.is_finite() && self.pitch_deg.is_finite(),
			"AimCS angles must be finite ({}, {})",
			self.yaw_deg,
			self.pitch_deg
		);
		ensure!(
			(1..=5).contains(&self.weapon_category),
			"AimCS weapon_category {} out of range 1..=5",
			self.weapon_category
		);
		ensure!(
			self.weapon_subtype <= 31,
			"AimCS weapon_subtype {} exceeds 5-bit range 0..=31",
			self.weapon_subtype
		);
		Ok(())
	}
}

#[inline]
fn quantize_angle_16(deg: f32) -> u32 {
	(((f64::from(deg.clamp(-90.0, 90.0)) + 90.0) / 180.0) * 65535.0).round() as u32
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum PoseTask {
	Sample {
		resource_idx: u16,
		time_norm: f32,
	},
	ZeroPose,
	SnapWeapon {
		src: u8,
		mode: u8,
	},
	Blend {
		kind: BlendKind,
		base: u8,
		target: u8,
		weight: u8,
		mask: Option<BoneMaskDag>,
	},
	AimCs {
		src: u8,
		params: AimCsParams,
	},
}

impl PoseTask {
	fn task_type(&self) -> u8 {
		match self {
			Self::Sample { .. } => TASK_SAMPLE,
			Self::ZeroPose => TASK_ZERO_POSE,
			Self::SnapWeapon { .. } => TASK_SNAP_WEAPON,
			Self::Blend { kind, .. } => *kind as u8,
			Self::AimCs { .. } => TASK_AIM_CS,
		}
	}

	fn deps(&self) -> ([u8; 2], usize) {
		match *self {
			Self::SnapWeapon { src, .. } | Self::AimCs { src, .. } => ([src, 0], 1),
			Self::Blend { base, target, .. } => ([base, target], 2),
			Self::Sample { .. } | Self::ZeroPose => ([0, 0], 0),
		}
	}
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PoseRecipe {
	pub(super) tasks: Vec<PoseTask>,
}

#[derive(Default)]
pub(super) struct RecipeScratch {
	topo: BitWriter,
	dyn_w: BitWriter,
}

impl PoseRecipe {
	pub(super) fn encode_into(&self, server_tick: u32, scratch: &mut RecipeScratch) -> Result<()> {
		let n = self.tasks.len();
		ensure!(
			(1..=MAX_RECIPE_TASKS).contains(&n),
			"pose recipe task count {n} out of range 1..={MAX_RECIPE_TASKS}"
		);
		let k = bit_width(n);
		let topo = &mut scratch.topo;
		topo.clear();
		topo.write_bits(k, 4);
		topo.write_bits(n as u32, k);

		let dyn_w = &mut scratch.dyn_w;
		dyn_w.clear();
		dyn_w.write_bits(server_tick, 32);

		for (task_idx, task) in self.tasks.iter().enumerate() {
			let ty = task.task_type();
			let (deps, dep_count) = task.deps();
			debug_assert_eq!(dep_count, NDEPS[usize::from(ty)]);

			topo.write_bits(u32::from(ty), 4);
			topo.write_bit(false);
			for &dep in &deps[..dep_count] {
				ensure!(
					usize::from(dep) < task_idx,
					"pose recipe task {task_idx} dependency {dep} is not acyclic"
				);
				topo.write_bits(u32::from(dep), k);
			}

			match task {
				PoseTask::Sample {
					resource_idx,
					time_norm,
				} => {
					ensure!(
						*resource_idx < WORLDMODEL_RESOURCE_COUNT,
						"Sample resource_idx {resource_idx} >= {WORLDMODEL_RESOURCE_COUNT}"
					);
					ensure!(time_norm.is_finite(), "Sample time_norm must be finite ({time_norm})");
					let time16 = (f64::from(time_norm.clamp(0.0, 1.0)) * 65535.0).round() as u32;
					dyn_w.write_bits(u32::from(*resource_idx), 10);
					dyn_w.write_bits(time16, 16);
				}
				PoseTask::ZeroPose => {}
				PoseTask::SnapWeapon { mode, .. } => {
					ensure!(*mode <= 2, "SnapWeapon mode {mode} out of range 0..=2");
					dyn_w.write_bits(u32::from(*mode), 2);
				}
				PoseTask::Blend { weight, mask, .. } => {
					dyn_w.write_bits(u32::from(*weight), 8);
					match mask {
						None => dyn_w.write_bit(false),
						Some(dag) => {
							dyn_w.write_bit(true);
							dag.encode(dyn_w)?;
						}
					}
				}
				PoseTask::AimCs { params, .. } => {
					params.validate()?;
					let yaw16 = quantize_angle_16(params.yaw_deg);
					let pitch16 = quantize_angle_16(params.pitch_deg);
					let b8 = (u32::from(params.weapon_subtype) << 3) | u32::from(params.weapon_category & 7);
					dyn_w.write_bits(yaw16, 16);
					dyn_w.write_bits(pitch16, 16);
					dyn_w.write_bits(u32::from(params.hand_ik_weight), 8);
					dyn_w.write_bits(u32::from(params.action_blend_weight), 8);
					dyn_w.write_bits(u32::from(params.crouch_weight), 8);
					dyn_w.write_bits(u32::from(params.weapon_drop), 8);
					dyn_w.write_bits(b8, 8);
				}
			}
		}

		Ok(())
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TopoTask {
	task_type: u8,
	deps: [u8; 2],
	dep_count: u8,
}

impl TopoTask {
	fn deps(&self) -> &[u8] {
		&self.deps[..usize::from(self.dep_count)]
	}
}

pub(super) fn decode_topology(bytes: &[u8]) -> Result<Vec<TopoTask>> {
	let mut reader = BitReader::new(bytes);
	let k = reader.read_bits(4)?;
	ensure!((1..=8).contains(&k), "topology bit width k={k} out of range 1..=8");
	let n = reader.read_bits(k)? as usize;
	ensure!(n >= 1, "topology task count must be >= 1");

	let mut tasks = Vec::with_capacity(n.min(bytes.len() * 2));
	for task_idx in 0..n {
		let ty = reader.read_bits(4)? as u8;
		let flag = reader.read_bit()?;
		ensure!(!flag, "topology task {task_idx} has non-zero flag");
		let dep_count = NDEPS[usize::from(ty)];
		let mut deps = [0u8; 2];
		for dep_slot in &mut deps[..dep_count] {
			let dep = reader.read_bits(k)? as usize;
			ensure!(
				dep < task_idx,
				"topology task {task_idx} dependency {dep} is not acyclic"
			);
			*dep_slot = dep as u8;
		}
		tasks.push(TopoTask {
			task_type: ty,
			deps,
			dep_count: dep_count as u8,
		});
	}

	let rem = reader.bits_left();
	ensure!(rem < 8, "topology has {rem} trailing unused bits");
	if rem > 0 {
		ensure!(
			reader.read_bits(rem as u32)? == 0,
			"topology has non-zero trailing padding bits"
		);
	}

	Ok(tasks)
}

fn decode_bone_mask_dag(reader: &mut BitReader<'_>) -> Result<BoneMaskDag> {
	let m = reader.read_bits(5)? as usize;
	ensure!(
		(1..=MAX_BONE_MASK_NODES).contains(&m),
		"bone mask node count {m} out of range 1..={MAX_BONE_MASK_NODES}"
	);
	let mk = bit_width(m);
	let mut nodes = Vec::with_capacity(m);
	for ni in 0..m {
		let op = reader.read_bits(3)?;
		let node = match op {
			MASK_OP_NAMED => {
				let id = reader.read_bits(4)? as u8;
				ensure!(id <= MAX_BONE_MASK_ID, "bone mask id {id} exceeds {MAX_BONE_MASK_ID}");
				BoneMaskNode::NamedMask(id)
			}
			MASK_OP_CONSTANT => BoneMaskNode::Constant(reader.read_bits(8)? as u8),
			MASK_OP_BLEND => {
				let a = reader.read_bits(mk)? as usize;
				let b = reader.read_bits(mk)? as usize;
				let weight = reader.read_bits(8)? as u8;
				ensure!(
					a != b && a < ni && b < ni,
					"bone mask blend ({a}, {b}) at node {ni} is invalid"
				);
				BoneMaskNode::Blend {
					a: a as u8,
					b: b as u8,
					weight,
				}
			}
			_ => bail!("invalid bone mask op {op} at node {ni}"),
		};
		nodes.push(node);
	}
	BoneMaskDag::from_nodes(nodes)
}

pub(super) fn decode_dynamic(topo: &[TopoTask], bytes: &[u8], max_resource_idx: u16) -> Result<()> {
	ensure!(!topo.is_empty(), "pose recipe topology is empty");
	let mut reader = BitReader::new(bytes);
	let _server_tick = reader.read_bits(32)?;

	for (task_idx, t) in topo.iter().enumerate() {
		let expected_deps = NDEPS
			.get(usize::from(t.task_type))
			.copied()
			.with_context(|| format!("invalid task_type {} at task {task_idx}", t.task_type))?;
		ensure!(
			usize::from(t.dep_count) == expected_deps,
			"task {task_idx} (type {}) dep_count {} != {expected_deps}",
			t.task_type,
			t.dep_count
		);
		for &dep in t.deps() {
			ensure!(
				usize::from(dep) < task_idx,
				"task {task_idx} dependency {dep} is not acyclic"
			);
		}

		match t.task_type {
			TASK_CACHED_POSE_WRITE | TASK_CACHED_POSE_READ => {
				let _ = reader.read_bits(6)?;
			}
			TASK_SAMPLE => {
				let resource_idx = reader.read_bits(10)? as u16;
				ensure!(
					resource_idx < max_resource_idx,
					"Sample resource_idx {resource_idx} >= {max_resource_idx} at task {task_idx}"
				);
				let _time16 = reader.read_bits(16)?;
			}
			TASK_REF_POSE | TASK_ZERO_POSE => {}
			TASK_SNAP_WEAPON => {
				let mode = reader.read_bits(2)?;
				ensure!(
					mode <= 2,
					"SnapWeapon mode {mode} out of range 0..=2 at task {task_idx}"
				);
			}
			7..=10 => {
				let _weight = reader.read_bits(8)?;
				if reader.read_bit()? {
					let _ = decode_bone_mask_dag(&mut reader)?;
				}
			}
			TASK_AIM_CS => {
				let _yaw16 = reader.read_bits(16)?;
				let _pitch16 = reader.read_bits(16)?;
				let _hand_ik_weight = reader.read_bits(8)?;
				let _action_blend_weight = reader.read_bits(8)?;
				let _crouch_weight = reader.read_bits(8)?;
				let _weapon_drop = reader.read_bits(8)?;
				let b8 = reader.read_bits(8)? as u8;
				let weapon_category = b8 & 7;
				ensure!(
					(1..=5).contains(&weapon_category),
					"AimCS weapon_category {weapon_category} out of range 1..=5 at task {task_idx}"
				);
			}
			TASK_FOOT_IK => bail!("unsupported FootIK task (type 15) at task {task_idx}"),
			other => bail!("unsupported pose recipe task type {other} at task {task_idx}"),
		}
	}

	Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RecipePaths {
	pub(super) slots: Path,
	pub(super) dynamic: Path,
	pub(super) active_slot: Path,
	pub(super) version: Path,
}

impl RecipePaths {
	pub(super) fn resolve(named: &NamedSchema, pawn_class: u32) -> Result<Self> {
		let req = |field: &str| {
			named
				.find_path(pawn_class, &["CBodyComponent", field])
				.with_context(|| format!("14155 target schema lacks {PAWN_CLASS_NAME}.CBodyComponent.{field}"))
		};
		let slots = req("m_animationController/m_SerializePoseRecipeAG2Slots")?;
		let dynamic = req("m_animationController/m_SerializePoseRecipeAG2Dynamic")?;
		let active_slot = req("m_animationController/m_nSerializePoseRecipeAG2ActiveSlot")?;
		let version = req("m_animationController/m_nSerializePoseRecipeVersionAG2")?;
		ensure!(
			slots.as_slice().len() == 2,
			"unexpected m_SerializePoseRecipeAG2Slots path depth {:?}",
			slots
		);
		ensure!(
			dynamic.as_slice().len() == 2,
			"unexpected m_SerializePoseRecipeAG2Dynamic path depth {:?}",
			dynamic
		);
		Ok(Self {
			slots,
			dynamic,
			active_slot,
			version,
		})
	}

	pub(super) fn slot_topology_path(&self, slot: u8) -> Path {
		let s = self.slots.as_slice();
		Path::from_slice(&[s[0], s[1], i32::from(slot), 0])
	}

	pub(super) fn dynamic_byte_path(&self, idx: usize) -> Path {
		let d = self.dynamic.as_slice();
		Path::from_slice(&[d[0], d[1], idx as i32])
	}
}

#[derive(Clone)]
pub(super) struct PawnRecipeSlots {
	slots: Vec<Vec<u8>>,
	last_used: [u64; MAX_RECIPE_SLOTS],
	use_seq: u64,
	sent_active_slot: u8,
	sent_version: i32,
	sent_dyn: Vec<u8>,
}

impl Default for PawnRecipeSlots {
	fn default() -> Self {
		Self {
			slots: Vec::new(),
			last_used: [0; MAX_RECIPE_SLOTS],
			use_seq: 0,
			sent_active_slot: 0,
			sent_version: 2,
			sent_dyn: Vec::new(),
		}
	}
}

impl PawnRecipeSlots {
	#[cfg(not(target_arch = "wasm32"))]
	pub(super) fn has_live(&self) -> bool {
		!self.slots.is_empty() || !self.sent_dyn.is_empty() || self.sent_version != 0
	}

	fn reset(&mut self) {
		self.slots.clear();
		self.last_used = [0; MAX_RECIPE_SLOTS];
		self.use_seq = 0;
		self.sent_active_slot = 0;
		self.sent_version = 2;
		self.sent_dyn.clear();
	}

	fn alloc_slot(&mut self, topo_bytes: &[u8]) -> (u8, bool) {
		self.use_seq += 1;
		let active = usize::from(self.sent_active_slot);
		if self.slots.get(active).is_some_and(|s| s == topo_bytes) {
			self.last_used[active] = self.use_seq;
			return (self.sent_active_slot, false);
		}
		if let Some(idx) = self.slots.iter().position(|s| s.as_slice() == topo_bytes) {
			self.last_used[idx] = self.use_seq;
			return (idx as u8, false);
		}
		if self.slots.len() < MAX_RECIPE_SLOTS {
			let idx = self.slots.len();
			self.slots.push(topo_bytes.to_vec());
			self.last_used[idx] = self.use_seq;
			return (idx as u8, true);
		}
		let idx = (0..MAX_RECIPE_SLOTS)
			.filter(|&i| i != active)
			.min_by_key(|&i| self.last_used[i])
			.unwrap();
		self.slots[idx].clear();
		self.slots[idx].extend_from_slice(topo_bytes);
		self.last_used[idx] = self.use_seq;
		(idx as u8, true)
	}

	pub(super) fn emit_delta(
		&mut self,
		paths: &RecipePaths,
		recipe: &PoseRecipe,
		server_tick: u32,
		is_create: bool,
		scratch: &mut RecipeScratch,
		out: &mut Vec<FieldValue>,
	) -> Result<()> {
		if is_create {
			self.reset();
		} else if self.sent_version != 2 {
			out.push(FieldValue {
				path: paths.version,
				value: Bits::zigzag(2),
			});
			self.sent_version = 2;
		}
		recipe.encode_into(server_tick, scratch)?;
		let topo_bytes = scratch.topo.finish_slice();
		let dyn_bytes = scratch.dyn_w.finish_slice();
		let prev_slots_len = self.slots.len();
		let (slot, slot_written) = self.alloc_slot(topo_bytes);

		if is_create || self.slots.len() != prev_slots_len {
			out.push(FieldValue {
				path: paths.slots,
				value: Bits::varint(self.slots.len() as u64),
			});
		}
		if is_create || slot_written {
			out.push(FieldValue {
				path: paths.slot_topology_path(slot),
				value: Bits::binary_block(&self.slots[usize::from(slot)]),
			});
		}
		if is_create || slot != self.sent_active_slot {
			out.push(FieldValue {
				path: paths.active_slot,
				value: Bits::varint(u64::from(slot)),
			});
			self.sent_active_slot = slot;
		}

		if is_create || dyn_bytes.len() != self.sent_dyn.len() {
			out.push(FieldValue {
				path: paths.dynamic,
				value: Bits::varint(dyn_bytes.len() as u64),
			});
		}
		for (idx, &byte) in dyn_bytes.iter().enumerate() {
			if is_create || self.sent_dyn.get(idx) != Some(&byte) {
				out.push(FieldValue {
					path: paths.dynamic_byte_path(idx),
					value: Bits::varint(u64::from(byte)),
				});
			}
		}
		self.sent_dyn.clear();
		self.sent_dyn.extend_from_slice(dyn_bytes);
		Ok(())
	}

	pub(super) fn emit_dead(&mut self, paths: &RecipePaths, is_create: bool, out: &mut Vec<FieldValue>) {
		if is_create {
			self.reset();
			self.sent_version = 0;
			out.push(FieldValue {
				path: paths.version,
				value: Bits::zigzag(0),
			});
			return;
		}
		let had_live = !self.slots.is_empty() || !self.sent_dyn.is_empty() || self.sent_version != 0;
		if !self.slots.is_empty() {
			self.slots.clear();
			self.last_used = [0; MAX_RECIPE_SLOTS];
			self.use_seq = 0;
			out.push(FieldValue {
				path: paths.slots,
				value: Bits::varint(0),
			});
		}
		if !self.sent_dyn.is_empty() {
			self.sent_dyn.clear();
			out.push(FieldValue {
				path: paths.dynamic,
				value: Bits::varint(0),
			});
		}
		if self.sent_active_slot != 0 {
			self.sent_active_slot = 0;
			out.push(FieldValue {
				path: paths.active_slot,
				value: Bits::varint(0),
			});
		}
		if had_live {
			self.sent_version = 0;
			out.push(FieldValue {
				path: paths.version,
				value: Bits::zigzag(0),
			});
		}
	}

	pub(super) fn emit_full_snapshot(&self, paths: &RecipePaths, out: &mut Vec<FieldValue>) {
		if self.slots.is_empty() || self.sent_dyn.is_empty() {
			return;
		}
		out.push(FieldValue {
			path: paths.slots,
			value: Bits::varint(self.slots.len() as u64),
		});
		for (idx, topo) in self.slots.iter().enumerate() {
			out.push(FieldValue {
				path: paths.slot_topology_path(idx as u8),
				value: Bits::binary_block(topo),
			});
		}
		out.push(FieldValue {
			path: paths.active_slot,
			value: Bits::varint(u64::from(self.sent_active_slot)),
		});
		out.push(FieldValue {
			path: paths.dynamic,
			value: Bits::varint(self.sent_dyn.len() as u64),
		});
		for (idx, &byte) in self.sent_dyn.iter().enumerate() {
			out.push(FieldValue {
				path: paths.dynamic_byte_path(idx),
				value: Bits::varint(u64::from(byte)),
			});
		}
	}

	pub(super) fn emit_full_dead_snapshot(paths: &RecipePaths, out: &mut Vec<FieldValue>) {
		out.push(FieldValue {
			path: paths.version,
			value: Bits::zigzag(0),
		});
	}
}
