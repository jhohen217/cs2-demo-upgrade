use crate::codec::{Command, EntityClasses, Entry, FieldValue, Path, QfEncoder, QuantizedFloat, Schema};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::schema_map::{NamedSchema, PAWN_CLASS_NAME};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};

const CELL_SIZE_UNITS: f32 = 512.0;
const TICK_RATE_HZ: f32 = 64.0;
const MAX_STEP_PER_TICK_UNITS: f32 = 64.0;

#[derive(Default)]
struct TrackedPawnMotion {
	cell: [f32; 3],
	offset: [f32; 3],
	last_sample: Option<(u32, [f32; 3])>,
	velocity: [f32; 3],
}

impl TrackedPawnMotion {
	fn world_position(&self) -> [f32; 3] {
		std::array::from_fn(|axis| self.cell[axis] * CELL_SIZE_UNITS + self.offset[axis])
	}
}

// Synthesizes 14089 `m_vecVelocity` from pre-14089 pawn position deltas (cell + local offset).
pub(super) struct PawnVelocityTracker<'a> {
	source_schema: &'a Schema,
	source_pawn_class: u32,
	target_pawn_class: u32,
	cell_paths: [Path; 3],
	offset_paths: [Path; 3],
	velocity_paths: [Path; 3],
	velocity_encoder: QfEncoder,
	pawns: BTreeMap<i32, TrackedPawnMotion>,
}

impl<'a> PawnVelocityTracker<'a> {
	pub(super) fn new(
		source_schema: &'a Schema,
		source_named: &NamedSchema,
		target_named: &NamedSchema,
	) -> Result<Self> {
		let source_pawn_class = source_named
			.class_id(PAWN_CLASS_NAME)
			.context("source schema lacks CCSPlayerPawn")?;
		let target_pawn_class = target_named
			.class_id(PAWN_CLASS_NAME)
			.context("target schema lacks CCSPlayerPawn")?;

		let origin_path = |axis: &str| {
			let key = format!("m_skeletonInstance.m_vecOrigin/{axis}");
			source_named
				.find_path(source_pawn_class, &["CBodyComponent", &key])
				.with_context(|| format!("source pawn lacks {key}"))
		};
		let velocity_path = |key: &str| {
			target_named
				.find_path(target_pawn_class, &[key])
				.with_context(|| format!("target pawn lacks {key}"))
		};

		// Matches 14089 send table declaration for `m_vecVelocity`: 18 bits, flags 4, -4096..4096.
		let velocity_encoder = QfEncoder::new(&QuantizedFloat::new(18, 4, -4096.0, 4096.0))?;

		Ok(Self {
			source_schema,
			source_pawn_class,
			target_pawn_class,
			cell_paths: [
				origin_path("m_cellX")?,
				origin_path("m_cellY")?,
				origin_path("m_cellZ")?,
			],
			offset_paths: [origin_path("m_vecX")?, origin_path("m_vecY")?, origin_path("m_vecZ")?],
			velocity_paths: [
				velocity_path("m_vecVelocity/m_vecX")?,
				velocity_path("m_vecVelocity/m_vecY")?,
				velocity_path("m_vecVelocity/m_vecZ")?,
			],
			velocity_encoder,
			pawns: BTreeMap::new(),
		})
	}

	fn apply_origin_fields(
		source_schema: &Schema,
		source_pawn_class: u32,
		cell_paths: &[Path; 3],
		offset_paths: &[Path; 3],
		motion: &mut TrackedPawnMotion,
		fields: &[FieldValue],
	) -> Result<bool> {
		let mut updated = false;
		for field in fields {
			if let Some(axis) = cell_paths.iter().position(|p| *p == field.path) {
				motion.cell[axis] =
					field_ops::decode_u32(source_schema, source_pawn_class, &field.path, &field.value)? as f32;
				updated = true;
			} else if let Some(axis) = offset_paths.iter().position(|p| *p == field.path) {
				motion.offset[axis] =
					field_ops::decode_f32(source_schema, source_pawn_class, &field.path, &field.value)?;
				updated = true;
			}
		}
		Ok(updated)
	}

	pub(super) fn observe_packet(
		&mut self,
		entries: &[Entry],
		classes: &EntityClasses,
		server_tick: u32,
	) -> Result<Vec<(i32, [f32; 3])>> {
		let mut changed = Vec::new();
		let mut active_this_tick = HashSet::new();

		for entry in entries {
			match &entry.command {
				Command::Create { class_id, fields, .. } if *class_id == self.source_pawn_class => {
					let mut motion = TrackedPawnMotion::default();
					Self::apply_origin_fields(
						self.source_schema,
						self.source_pawn_class,
						&self.cell_paths,
						&self.offset_paths,
						&mut motion,
						fields,
					)?;
					motion.last_sample = Some((server_tick, motion.world_position()));
					self.pawns.insert(entry.index, motion);
					active_this_tick.insert(entry.index);
				}
				Command::Update { fields, .. } => {
					let Some(motion) = self.pawns.get_mut(&entry.index) else {
						continue;
					};
					if !Self::apply_origin_fields(
						self.source_schema,
						self.source_pawn_class,
						&self.cell_paths,
						&self.offset_paths,
						motion,
						fields,
					)? {
						continue;
					}
					active_this_tick.insert(entry.index);
					let now = motion.world_position();
					if let Some((prev_tick, prev_pos)) = motion.last_sample.filter(|&(t, _)| server_tick > t) {
						let dt = (server_tick - prev_tick) as f32;
						let delta: [f32; 3] = std::array::from_fn(|i| now[i] - prev_pos[i]);
						let distance = delta.iter().map(|d| d * d).sum::<f32>().sqrt();
						let velocity = if distance > MAX_STEP_PER_TICK_UNITS * dt {
							[0.0; 3]
						} else {
							delta.map(|d| d * TICK_RATE_HZ / dt)
						};
						if velocity != motion.velocity {
							motion.velocity = velocity;
							changed.push((entry.index, velocity));
						}
					}
					motion.last_sample = Some((server_tick, now));
				}
				Command::Delete => {
					self.pawns.remove(&entry.index);
				}
				_ => {}
			}
		}

		for (&entity_index, motion) in &mut self.pawns {
			if active_this_tick.contains(&entity_index) {
				continue;
			}
			if classes.is_out_of_pvs(entity_index) {
				motion.velocity = [0.0; 3];
				continue;
			}
			motion.last_sample = Some((server_tick, motion.world_position()));
			if motion.velocity != [0.0; 3] {
				motion.velocity = [0.0; 3];
				changed.push((entity_index, [0.0; 3]));
			}
		}

		Ok(changed)
	}

	fn encode_velocity(&self, velocity: [f32; 3]) -> Vec<FieldValue> {
		let mut out: Vec<FieldValue> = (0..3)
			.map(|axis| FieldValue {
				path: self.velocity_paths[axis],
				value: self.velocity_encoder.encode(velocity[axis]).clone(),
			})
			.collect();
		out.sort_by(|a, b| a.path.as_slice().cmp(b.path.as_slice()));
		out
	}

	pub(super) fn inject_updates(&self, converted: &mut Vec<Entry>, moved: &[(i32, [f32; 3])]) {
		for &(entity_index, velocity) in moved {
			field_ops::merge_entity_fields(converted, entity_index, self.encode_velocity(velocity));
		}
	}

	pub(super) fn inject_checkpoint_velocities(&self, converted: &mut [Entry]) {
		for entry in converted {
			if let Command::Create { class_id, fields, .. } = &mut entry.command
				&& *class_id == self.target_pawn_class
				&& let Some(velocity) = self
					.pawns
					.get(&entry.index)
					.map(|m| m.velocity)
					.filter(|&v| v != [0.0; 3])
			{
				FieldEditor::new(fields).upsert_all(self.encode_velocity(velocity));
			}
		}
	}
}
