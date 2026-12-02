use super::ag2_symbols::Ag2Symbols;
use super::effects::{EffectEmitter, PlayerHurtEvent};
use super::inputs::{CardinalDir, hit_direction};
use super::pawn::{DUCK_VIEW, FLINCH_FIRE_TIMER_SECS, FLINCH_TIMER_SECS};
pub(super) use super::pawn::{MAX_DT_SECS, MIN_DT_SECS, MOVETYPE_LADDER, PawnBaseline, PawnPaths, PawnState};
use super::port::Report;
use super::recipe::{PawnRecipeSlots, RecipeScratch};
use super::weapons::{
	TICK_RATE_HZ, WeaponAction, WeaponBaseline, WeaponPaths, WeaponState, cz75_full_reserve, weapon_paths_for,
};
use crate::assets::ag2::Ag2Bundle;
use crate::codec::{Bits, Command, EntityClasses, Entry, FieldValue, Path, Schema};
use crate::convert::bench::StageTimings;
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::schema_map::NamedSchema;
use crate::demo::NetMessage;
use anyhow::Result;
use std::collections::BTreeMap;

pub(super) struct Ag2Tracker {
	pub(super) pawn_paths: PawnPaths,
	#[allow(clippy::option_option)]
	pub(super) weapon_paths: Vec<Option<Option<WeaponPaths>>>,
	pawn_baseline: PawnBaseline,
	weapon_baselines: BTreeMap<u32, WeaponBaseline>,
	pub(super) pawns: BTreeMap<i32, PawnState>,
	pub(super) weapons: BTreeMap<i32, WeaponState>,
	active_weapons: Vec<i32>,
	created_pawns: Vec<i32>,
	created_weapons: Vec<i32>,
	skipped_pawns: Vec<i32>,
	skipped_weapons: Vec<i32>,
	recipe_scratch: RecipeScratch,
	pub(super) prev_tick: u32,
	pub(super) cam_last_tick: Option<u32>,
	cz75_full_reserve: i32,
}

pub(super) struct ApplyCtx<'a> {
	pub(super) schema: &'a Schema,
	pub(super) named: &'a NamedSchema,
	pub(super) bundle: &'a Ag2Bundle,
	pub(super) syms: &'a Ag2Symbols,
	pub(super) classes: &'a EntityClasses,
	pub(super) hurt_events: &'a [PlayerHurtEvent],
	pub(super) is_full_packet: bool,
	pub(super) server_tick: u32,
	pub(super) effects: &'a mut EffectEmitter,
	pub(super) extra_msgs: &'a mut Vec<NetMessage>,
	pub(super) report: &'a mut Report,
	pub(super) timings: &'a mut StageTimings,
}

impl Ag2Tracker {
	pub(super) fn new(schema: &Schema, named: &NamedSchema, source_patch: i32) -> Result<Self> {
		Ok(Self {
			pawn_paths: PawnPaths::resolve(schema, named)?,
			weapon_paths: vec![None; schema.classes.len()],
			pawn_baseline: PawnBaseline::default(),
			weapon_baselines: BTreeMap::new(),
			pawns: BTreeMap::new(),
			weapons: BTreeMap::new(),
			active_weapons: Vec::new(),
			created_pawns: Vec::new(),
			created_weapons: Vec::new(),
			skipped_pawns: Vec::new(),
			skipped_weapons: Vec::new(),
			recipe_scratch: RecipeScratch::default(),
			prev_tick: 0,
			cam_last_tick: None,
			cz75_full_reserve: cz75_full_reserve(source_patch),
		})
	}

	pub(super) fn wants_baseline(&mut self, schema: &Schema, named: &NamedSchema, class_id: u32) -> Result<bool> {
		Ok(class_id == self.pawn_paths.pawn_class
			|| weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)?.is_some())
	}

	pub(super) fn weapon_h_sequence_path(
		&mut self,
		schema: &Schema,
		named: &NamedSchema,
		class_id: u32,
	) -> Result<Option<Path>> {
		Ok(weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)?.map(|wp| wp.h_sequence))
	}

	pub(super) fn record_baseline(
		&mut self,
		schema: &Schema,
		named: &NamedSchema,
		class_id: u32,
		fields: &[FieldValue],
	) -> Result<()> {
		if class_id == self.pawn_paths.pawn_class {
			let pp = &self.pawn_paths;
			let mut base = PawnBaseline::default();
			for f in fields {
				match f.path {
					p if p == pp.life_state => base.life_state = field_ops::decode_u32(schema, class_id, &p, &f.value)?,
					p if p == pp.team => base.team = field_ops::decode_u32(schema, class_id, &p, &f.value)? as u8,
					p if p == pp.flags => base.flags = field_ops::decode_u32(schema, class_id, &p, &f.value)?,
					p if p == pp.move_type => base.move_type = field_ops::decode_u64(schema, class_id, &p, &f.value)?,
					p if p == pp.duck_amount => {
						base.duck_amount = field_ops::decode_f32(schema, class_id, &p, &f.value)?
					}
					p if p == pp.is_walking => {
						base.is_walking = field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0;
					}
					p if p == pp.is_defusing => {
						base.is_defusing = field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0;
					}
					p if p == pp.is_scoped => {
						base.is_scoped = field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0;
					}
					p if p == pp.flash_duration => {
						base.flash_duration = field_ops::decode_f32(schema, class_id, &p, &f.value)?;
					}
					p if p == pp.flash_max_alpha => {
						base.flash_max_alpha = field_ops::decode_f32(schema, class_id, &p, &f.value)?;
					}
					p if p == pp.active_weapon => {
						base.active_weapon_handle = field_ops::read_entity_handle(&f.value).map(|(h, _)| h);
					}
					_ => {}
				}
			}
			self.pawn_baseline = base;
			return Ok(());
		}

		let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)? else {
			return Ok(());
		};
		let mut base = WeaponBaseline::default();
		for f in fields {
			match f.path {
				p if wp.item_def == Some(p) => {
					base.item_def = Some(field_ops::decode_u32(schema, class_id, &p, &f.value)?);
				}
				p if wp.silencer_on == Some(p) => {
					base.silencer_on = Some(field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0);
				}
				p if p == wp.clip1 => {
					base.clip1 = Some(field_ops::decode_u32(schema, class_id, &p, &f.value)? as i32);
				}
				p if wp.reserve_ammo_0 == Some(p) => {
					base.reserve_ammo = Some(field_ops::read_zigzag32(&f.value)?);
				}
				_ => {}
			}
		}
		self.weapon_baselines.insert(class_id, base);
		Ok(())
	}

	pub(super) fn apply(&mut self, ctx: &mut ApplyCtx<'_>, entries: &mut Vec<Entry>) -> Result<()> {
		if ctx.is_full_packet {
			return self.apply_full_packet(ctx.schema, ctx.named, entries);
		}

		let schema = ctx.schema;
		let named = ctx.named;
		let bundle = ctx.bundle;
		let syms = ctx.syms;
		let server_tick = ctx.server_tick;

		let dt = if self.prev_tick == 0 {
			MIN_DT_SECS
		} else {
			(server_tick.saturating_sub(self.prev_tick) as f32 / TICK_RATE_HZ).clamp(MIN_DT_SECS, MAX_DT_SECS)
		};
		self.prev_tick = server_tick;

		for w in self.weapons.values_mut() {
			w.advance_timers(dt, syms);
		}
		for p in self.pawns.values_mut() {
			p.advance_timers(dt, syms);
		}

		self.created_pawns.clear();
		self.created_weapons.clear();
		self.skipped_pawns.clear();
		self.skipped_weapons.clear();

		for entry in entries.iter_mut() {
			let idx = entry.index;
			match &mut entry.command {
				Command::Create { class_id, fields, .. } => {
					self.pawns.remove(&idx);
					self.weapons.remove(&idx);
					if *class_id == self.pawn_paths.pawn_class {
						let mut pawn = PawnState::new(&self.pawn_baseline, bundle, syms);
						pawn.decode_fields(schema, &self.pawn_paths, fields, true)?;
						self.pawns.insert(idx, pawn);
						self.created_pawns.push(idx);
					} else if let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, *class_id)? {
						fields.retain(|f| f.path != wp.h_sequence);
						let base = self.weapon_baselines.get(class_id).cloned().unwrap_or_default();
						let mut wpn = WeaponState::new(*class_id, &wp.class_name, &base, self.cz75_full_reserve, syms);
						wpn.decode_fields(schema, wp, fields, true, syms)?;
						self.weapons.insert(idx, wpn);
						self.created_weapons.push(idx);
					}
				}
				Command::Update { fields, .. } => {
					let Some(class_id) = ctx.classes.get(idx) else { continue };
					if class_id == self.pawn_paths.pawn_class {
						if let Some(pawn) = self.pawns.get_mut(&idx) {
							pawn.decode_fields(schema, &self.pawn_paths, fields, false)?;
						}
					} else if let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)? {
						fields.retain(|f| {
							f.path != wp.h_sequence && f.path != wp.seq_start_time && Some(f.path) != wp.anim_time
						});
						if let Some(wpn) = self.weapons.get_mut(&idx) {
							wpn.decode_fields(schema, wp, fields, false, syms)?;
						}
					}
				}
				Command::Leave => {
					if self.pawns.contains_key(&idx) {
						self.skipped_pawns.push(idx);
					}
					if self.weapons.contains_key(&idx) {
						self.skipped_weapons.push(idx);
					}
				}
				Command::Delete => {
					self.pawns.remove(&idx);
					self.weapons.remove(&idx);
					self.skipped_pawns.push(idx);
					self.skipped_weapons.push(idx);
				}
				Command::UpdateNoFields { .. } => {}
			}
		}

		for hurt in ctx.hurt_events {
			let attacker_origin = hurt
				.attacker_entity
				.and_then(|aid| self.pawns.get(&aid))
				.map(PawnState::world_origin);
			let Some(victim) = self.pawns.get_mut(&hurt.victim_entity) else {
				continue;
			};
			if victim.life_state != 0 {
				continue;
			}
			let facing = if victim.rotation_init {
				victim.rotation_yaw
			} else {
				victim.eye_yaw
			};
			let dir = hit_direction(victim.world_origin(), facing, attacker_origin);
			if hurt.hitgroup == 1 {
				victim.flinch_head_type = match dir {
					CardinalDir::North => syms.flinch_head_north,
					CardinalDir::South => syms.flinch_head_south,
					CardinalDir::East => syms.flinch_head_east,
					CardinalDir::West => syms.flinch_head_west,
				};
				victim.flinch_head_timer = FLINCH_TIMER_SECS;
				victim.flinch_head_restart = true;
			} else {
				victim.flinch_body_type = match hurt.hitgroup {
					3 => match dir {
						CardinalDir::South => syms.flinch_body_stomach_south,
						_ => syms.flinch_body_stomach_north,
					},
					4 => syms.flinch_body_arm_left,
					5 => syms.flinch_body_arm_right,
					6 => syms.flinch_body_leg_left,
					7 => syms.flinch_body_leg_right,
					_ => match dir {
						CardinalDir::North => syms.flinch_body_chest_north,
						CardinalDir::South => syms.flinch_body_chest_south,
						CardinalDir::East => syms.flinch_body_chest_east,
						CardinalDir::West => syms.flinch_body_chest_west,
					},
				};
				victim.flinch_body_timer = FLINCH_TIMER_SECS;
				victim.flinch_body_restart = true;
			}
			if matches!(hurt.weapon.as_str(), "inferno" | "molotov" | "incgrenade") {
				victim.flinch_fire_timer = FLINCH_FIRE_TIMER_SECS;
			}
			ctx.report.flinches_triggered += 1;
		}

		self.active_weapons.clear();
		for pawn in self.pawns.values() {
			if pawn.life_state == 0
				&& let Some(w_idx) = pawn.active_weapon_entity
			{
				self.active_weapons.push(w_idx);
			}
		}
		for (&w_idx, wpn) in &mut self.weapons {
			let now_active = self.active_weapons.contains(&w_idx);
			let was_active = wpn.is_active;
			wpn.is_active = now_active;
			if now_active && !was_active {
				wpn.deploy_tick = Some(server_tick.saturating_add(1).saturating_mul(2));
			} else if !now_active && was_active {
				wpn.action = WeaponAction::idle(syms);
			}
		}

		// Defer `sent_*` mutations while out-of-PVS so re-entering visibility emits the pending delta.
		for (&w_idx, wpn) in &mut self.weapons {
			let is_create = self.created_weapons.contains(&w_idx);
			if self.skipped_weapons.contains(&w_idx) || (!is_create && ctx.classes.is_out_of_pvs(w_idx)) {
				continue;
			}
			let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, wpn.class_id)? else {
				continue;
			};

			let active = wpn.is_active;
			let deploy_tick = if active { wpn.deploy_tick } else { None };
			let alg = if active { 6 } else { 2 };
			let master = i32::from(active);
			let mut wpn_out = Vec::new();
			if is_create || wpn.sent_alg != Some(alg) {
				wpn_out.push(FieldValue {
					path: wp.anim_alg,
					value: Bits::varint(u64::from(alg)),
				});
				wpn.sent_alg = Some(alg);
			}
			if is_create || wpn.sent_master != Some(master) {
				wpn_out.push(FieldValue {
					path: wp.sec_master_count,
					value: Bits::zigzag(master),
				});
				wpn.sent_master = Some(master);
			}
			if let Some(dtick) = deploy_tick
				&& (is_create || wpn.sent_deploy_tick != Some(dtick))
			{
				wpn_out.push(FieldValue {
					path: wp.deploy_tick,
					value: Bits::varint(u64::from(dtick)),
				});
				wpn.sent_deploy_tick = Some(dtick);
			}
			if !wpn_out.is_empty() {
				field_ops::merge_entity_fields(entries, w_idx, wpn_out);
			}
		}

		let cam_ticks = self
			.cam_last_tick
			.map_or(1, |t| server_tick.saturating_sub(t).clamp(1, 64));
		self.cam_last_tick = Some(server_tick);
		for pawn in self.pawns.values_mut() {
			let planting = pawn
				.active_weapon_entity
				.and_then(|w| self.weapons.get(&w))
				.is_some_and(|w| w.started_arming);
			pawn.step_camera(cam_ticks, planting);
		}

		for (&pawn_idx, pawn) in &mut self.pawns {
			let is_create = self.created_pawns.contains(&pawn_idx);
			if self.skipped_pawns.contains(&pawn_idx) || (!is_create && ctx.classes.is_out_of_pvs(pawn_idx)) {
				continue;
			}

			let mut pawn_out = Vec::new();
			let alive = pawn.life_state == 0;
			let raw_handle = if alive { pawn.active_weapon_handle } else { None };
			let active_wpn_idx = if alive { pawn.active_weapon_entity } else { None };

			if is_create {
				pawn.ser_context_iter = 1;
				pawn.sent_sec_handle = raw_handle;
				pawn_out.push(FieldValue {
					path: self.pawn_paths.secondary_skeletons,
					value: Bits::varint(u64::from(raw_handle.is_some())),
				});
				if let Some(h) = raw_handle {
					pawn_out.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons_0,
						value: Bits::varint(u64::from(h)),
					});
				}
				pawn_out.push(FieldValue {
					path: self.pawn_paths.ser_context_iter,
					value: Bits::zigzag(pawn.ser_context_iter),
				});
			} else if raw_handle != pawn.sent_sec_handle {
				let prev_len = usize::from(pawn.sent_sec_handle.is_some());
				let new_len = usize::from(raw_handle.is_some());
				if new_len != prev_len {
					pawn_out.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons,
						value: Bits::varint(new_len as u64),
					});
				}
				if let Some(h) = raw_handle {
					pawn_out.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons_0,
						value: Bits::varint(u64::from(h)),
					});
				}
				pawn.sent_sec_handle = raw_handle;
				pawn.ser_context_iter += 1;
				pawn_out.push(FieldValue {
					path: self.pawn_paths.ser_context_iter,
					value: Bits::zigzag(pawn.ser_context_iter),
				});
			}

			pawn.emit_cam_delta(&self.pawn_paths, is_create, &mut pawn_out);

			if !alive {
				pawn.clear_dead_state(syms);
				pawn.slots.emit_dead(&self.pawn_paths.recipe, is_create, &mut pawn_out);
				if !pawn_out.is_empty() {
					field_ops::merge_entity_fields(entries, pawn_idx, pawn_out);
				}
				continue;
			}

			let active_wpn = active_wpn_idx.and_then(|wi| self.weapons.get_mut(&wi));
			let (recipe_emitted, particles, mag_drop) = pawn.step_alive_ag2(
				active_wpn,
				&self.pawn_paths,
				bundle,
				syms,
				server_tick,
				dt,
				is_create,
				&mut self.recipe_scratch,
				&mut pawn_out,
				ctx.timings,
			)?;
			if recipe_emitted {
				ctx.report.recipes_emitted += 1;
			}
			if !pawn_out.is_empty() {
				field_ops::merge_entity_fields(entries, pawn_idx, pawn_out);
			}
			if let Some(weapon_handle) = raw_handle {
				for ev in &particles {
					if ctx.effects.emit_particle(ev, bundle, weapon_handle, ctx.extra_msgs)? {
						ctx.report.particles_emitted += 1;
					}
				}
			}
			if let Some(bone_token) = mag_drop {
				ctx.effects.emit_mag_drop(pawn_idx, bone_token, ctx.extra_msgs);
				ctx.report.mag_drops_emitted += 1;
			}
		}

		Ok(())
	}

	fn apply_full_packet(&mut self, schema: &Schema, named: &NamedSchema, entries: &mut [Entry]) -> Result<()> {
		for entry in entries.iter_mut() {
			let Command::Create { class_id, fields, .. } = &mut entry.command else {
				continue;
			};
			if *class_id == self.pawn_paths.pawn_class {
				let (life_state, active_weapon_handle, ser_context_iter) =
					if let Some(pawn) = self.pawns.get(&entry.index) {
						(pawn.life_state, pawn.active_weapon_handle, pawn.ser_context_iter.max(1))
					} else {
						let mut life = self.pawn_baseline.life_state;
						let mut handle = self.pawn_baseline.active_weapon_handle;
						for f in fields.iter() {
							if f.path == self.pawn_paths.life_state {
								life = field_ops::decode_u32(schema, self.pawn_paths.pawn_class, &f.path, &f.value)?;
							} else if f.path == self.pawn_paths.active_weapon {
								handle = field_ops::read_entity_handle(&f.value).map(|(h, _)| h);
							}
						}
						(life, handle, 1)
					};
				let mut extra = Vec::new();
				let (mut cam_duck_view, mut cam_duck_root, mut cam_plant_view, mut cam_dead) =
					if let Some(pawn) = self.pawns.get(&entry.index) {
						(
							pawn.cam_duck_view,
							pawn.cam_duck_root,
							pawn.cam_plant_view,
							pawn.life_state != 0,
						)
					} else {
						(0.0, 0.0, 0.0, false)
					};
				let tracked = self.pawns.contains_key(&entry.index);
				let mut fp_duck = 0.0f32;
				for f in fields.iter() {
					if f.path == self.pawn_paths.duck_amount {
						fp_duck = field_ops::decode_f32(schema, self.pawn_paths.pawn_class, &f.path, &f.value)?;
					} else if f.path == self.pawn_paths.life_state {
						cam_dead = field_ops::decode_u32(schema, self.pawn_paths.pawn_class, &f.path, &f.value)? != 0;
					}
				}
				if cam_dead {
					cam_duck_view = 0.0;
					cam_duck_root = 0.0;
					cam_plant_view = 0.0;
				} else if !tracked {
					cam_duck_view = DUCK_VIEW * fp_duck;
				}
				for (path, val) in [
					(self.pawn_paths.duck_view, cam_duck_view),
					(self.pawn_paths.duck_root, cam_duck_root),
					(self.pawn_paths.bomb_plant_view, cam_plant_view),
				] {
					extra.push(FieldValue {
						path,
						value: Bits::f32(val),
					});
				}
				extra.push(FieldValue {
					path: self.pawn_paths.anim_graph_enabled,
					value: Bits::bit(!cam_dead),
				});
				let alive = life_state == 0;
				if alive && let Some(pawn) = self.pawns.get(&entry.index) {
					pawn.slots.emit_full_snapshot(&self.pawn_paths.recipe, &mut extra);
				} else if !alive {
					PawnRecipeSlots::emit_full_dead_snapshot(&self.pawn_paths.recipe, &mut extra);
				}
				let raw_handle = if alive { active_weapon_handle } else { None };
				extra.push(FieldValue {
					path: self.pawn_paths.secondary_skeletons,
					value: Bits::varint(u64::from(raw_handle.is_some())),
				});
				if let Some(h) = raw_handle {
					extra.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons_0,
						value: Bits::varint(u64::from(h)),
					});
				}
				extra.push(FieldValue {
					path: self.pawn_paths.ser_context_iter,
					value: Bits::zigzag(ser_context_iter),
				});
				FieldEditor::new(fields).upsert_all(extra);
			} else if let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, *class_id)? {
				let h_seq_path = wp.h_sequence;
				let seq_start_path = wp.seq_start_time;
				let anim_alg_path = wp.anim_alg;
				let sec_master_path = wp.sec_master_count;
				let deploy_tick_path = wp.deploy_tick;
				fields.retain(|f| f.path != h_seq_path);
				let wpn_opt = self.weapons.get(&entry.index);
				let active = wpn_opt.is_some_and(|w| w.is_active);
				if active {
					fields.retain(|f| f.path != seq_start_path);
				}
				let alg: u32 = if active { 6 } else { 2 };
				let master = i32::from(active);
				let mut editor = FieldEditor::new(fields);
				editor.upsert(anim_alg_path, Bits::varint(u64::from(alg)));
				editor.upsert(sec_master_path, Bits::zigzag(master));
				if active && let Some(dtick) = wpn_opt.and_then(|w| w.deploy_tick) {
					editor.upsert(deploy_tick_path, Bits::varint(u64::from(dtick)));
				}
			}
		}
		Ok(())
	}
}
