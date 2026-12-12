use super::FL_ONGROUND;
use super::ag2_eval::Ag2Instance;
use super::ag2_symbols::{Ag2Symbols, ClipKind, FiredParticle};
use super::inputs::build_ag2_inputs;
use super::recipe::{PawnRecipeSlots, PoseRecipe, PoseTask, RecipePaths, RecipeScratch};
use super::weapons::{TICK_RATE_HZ, WeaponAction, WeaponState};
use crate::assets::ag2::{Ag2Bundle, SymbolId};
use crate::codec::{Bits, Decoder, FieldValue, Path, Schema, Value};
use crate::convert::bench::{StageTimings, Timer};
use crate::convert::field_ops::{self, decode_f32_with, decode_u32_with, decode_u64_with};
use crate::convert::schema_map::{NamedSchema, PAWN_CLASS_NAME};
use anyhow::{Context, Result};

const CELL_SIZE_UNITS: f32 = 512.0;
pub(super) const MIN_DT_SECS: f32 = 1.0 / TICK_RATE_HZ;
pub(super) const MAX_DT_SECS: f32 = 0.25;
pub(super) const FLINCH_TIMER_SECS: f32 = 0.35;
pub(super) const FLINCH_FIRE_TIMER_SECS: f32 = 0.6;
const TELEPORT_RESET_DIST: f32 = 64.0;
const DEPLOY_MAX_TICKS: u32 = 180;
pub(super) const MOVETYPE_LADDER: u64 = 9;

// 14155 moved duck/bomb-plant camera offsets from client-computed to server-networked fields
// (camera height = 64 + duck_view + duck_root + plant_view). Constants measured from native 14155 demos:
// duck/root slew at 90 u/s (64 Hz); crouching drops view by 18 u; mid-air crouch shifts hull by 9 u
// (compensated by duck_root); planting C4 drops view by 8 u at 0.8 u/tick.
const DUCK_RATE: f32 = 90.0 / 64.0;
const PLANT_RATE: f32 = 0.8;
pub(super) const DUCK_VIEW: f32 = -18.0;
const AIR_ROOT: f32 = 9.0;
const PLANT_VIEW: f32 = -8.0;

fn step_toward(v: f32, to: f32, rate: f32) -> f32 {
	if v < to { (v + rate).min(to) } else { (v - rate).max(to) }
}

#[derive(Clone, Copy)]
struct PawnDecoders {
	life_state: Decoder,
	team: Decoder,
	flags: Decoder,
	move_type: Decoder,
	eye_angles: Decoder,
	rotation: Decoder,
	vel_x: Decoder,
	vel_y: Decoder,
	vel_z: Decoder,
	cell_x: Decoder,
	cell_y: Decoder,
	cell_z: Decoder,
	pos_x: Decoder,
	pos_y: Decoder,
	pos_z: Decoder,
	duck_amount: Decoder,
	is_walking: Decoder,
	is_defusing: Decoder,
	is_scoped: Decoder,
	flash_duration: Decoder,
	flash_max_alpha: Decoder,
}

#[derive(Clone, Copy)]
pub(super) struct PawnPaths {
	pub(super) pawn_class: u32,
	pub(super) life_state: Path,
	pub(super) team: Path,
	pub(super) flags: Path,
	pub(super) move_type: Path,
	eye_angles: Path,
	rotation: Path,
	vel_x: Path,
	vel_y: Path,
	vel_z: Path,
	cell_x: Path,
	cell_y: Path,
	cell_z: Path,
	pos_x: Path,
	pos_y: Path,
	pos_z: Path,
	pub(super) duck_amount: Path,
	pub(super) duck_view: Path,
	pub(super) duck_root: Path,
	pub(super) bomb_plant_view: Path,
	pub(super) anim_graph_enabled: Path,
	pub(super) is_walking: Path,
	pub(super) is_defusing: Path,
	pub(super) is_scoped: Path,
	pub(super) flash_duration: Path,
	pub(super) flash_max_alpha: Path,
	pub(super) active_weapon: Path,
	pub(super) secondary_skeletons: Path,
	pub(super) secondary_skeletons_0: Path,
	pub(super) ser_context_iter: Path,
	pub(super) recipe: RecipePaths,
	dec: PawnDecoders,
}

impl PawnPaths {
	pub(super) fn resolve(schema: &Schema, named: &NamedSchema) -> Result<Self> {
		let pawn_class = named
			.class_id(PAWN_CLASS_NAME)
			.context("14155 target schema lacks CCSPlayerPawn")?;
		let req = |parts: &[&str]| {
			named
				.find_path(pawn_class, parts)
				.with_context(|| format!("14155 target schema lacks {PAWN_CLASS_NAME}.{}", parts.join(".")))
		};
		let secondary_skeletons = req(&["CBodyComponent", "m_animationController/m_vecSecondarySkeletons"])?;
		let mut sec0 = secondary_skeletons.as_slice().to_vec();
		sec0.push(0);
		let secondary_skeletons_0 = Path::from_slice(&sec0);
		let ser_context_iter = req(&[
			"CBodyComponent",
			"m_animationController/m_nServerSerializationContextIteration",
		])?;

		field_ops::check_fixed(
			schema,
			pawn_class,
			&secondary_skeletons,
			&Bits::varint(1),
			Value::U32(1),
		)?;
		field_ops::check_fixed(
			schema,
			pawn_class,
			&secondary_skeletons_0,
			&Bits::varint(12345),
			Value::U32(12345),
		)?;
		field_ops::check_fixed(schema, pawn_class, &ser_context_iter, &Bits::zigzag(1), Value::I32(1))?;

		let life_state = req(&["m_lifeState"])?;
		let team = req(&["m_iTeamNum"])?;
		let flags = req(&["m_fFlags"])?;
		let move_type = req(&["m_MoveType"])?;
		let eye_angles = req(&["m_angEyeAngles"])?;
		let rotation = req(&["CBodyComponent", "m_skeletonInstance/m_angRotation"])?;
		let vel_x = req(&["m_vecVelocity/m_vecX"])?;
		let vel_y = req(&["m_vecVelocity/m_vecY"])?;
		let vel_z = req(&["m_vecVelocity/m_vecZ"])?;
		let cell_x = req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_cellX"])?;
		let cell_y = req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_cellY"])?;
		let cell_z = req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_cellZ"])?;
		let pos_x = req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_vecX"])?;
		let pos_y = req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_vecY"])?;
		let pos_z = req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_vecZ"])?;
		let duck_amount = req(&["m_pMovementServices", "m_flDuckAmount"])?;
		let is_walking = req(&["m_bIsWalking"])?;
		let is_defusing = req(&["m_bIsDefusing"])?;
		let is_scoped = req(&["m_bIsScoped"])?;
		let flash_duration = req(&["m_flFlashDuration"])?;
		let flash_max_alpha = req(&["m_flFlashMaxAlpha"])?;
		let dec_of = |p: &Path| schema.decoder(pawn_class, p);
		let dec = PawnDecoders {
			life_state: dec_of(&life_state)?,
			team: dec_of(&team)?,
			flags: dec_of(&flags)?,
			move_type: dec_of(&move_type)?,
			eye_angles: dec_of(&eye_angles)?,
			rotation: dec_of(&rotation)?,
			vel_x: dec_of(&vel_x)?,
			vel_y: dec_of(&vel_y)?,
			vel_z: dec_of(&vel_z)?,
			cell_x: dec_of(&cell_x)?,
			cell_y: dec_of(&cell_y)?,
			cell_z: dec_of(&cell_z)?,
			pos_x: dec_of(&pos_x)?,
			pos_y: dec_of(&pos_y)?,
			pos_z: dec_of(&pos_z)?,
			duck_amount: dec_of(&duck_amount)?,
			is_walking: dec_of(&is_walking)?,
			is_defusing: dec_of(&is_defusing)?,
			is_scoped: dec_of(&is_scoped)?,
			flash_duration: dec_of(&flash_duration)?,
			flash_max_alpha: dec_of(&flash_max_alpha)?,
		};

		Ok(Self {
			pawn_class,
			life_state,
			team,
			flags,
			move_type,
			eye_angles,
			rotation,
			vel_x,
			vel_y,
			vel_z,
			cell_x,
			cell_y,
			cell_z,
			pos_x,
			pos_y,
			pos_z,
			duck_amount,
			duck_view: req(&["m_pMovementServices", "m_flDuckViewOffset"])?,
			duck_root: req(&["m_pMovementServices", "m_flDuckRootOffset"])?,
			bomb_plant_view: req(&["m_pMovementServices", "m_flBombPlantViewOffset"])?,
			anim_graph_enabled: req(&["m_bAnimGraphUpdateEnabled"])?,
			is_walking,
			is_defusing,
			is_scoped,
			flash_duration,
			flash_max_alpha,
			active_weapon: req(&["m_pWeaponServices", "m_hActiveWeapon"])?,
			secondary_skeletons,
			secondary_skeletons_0,
			ser_context_iter,
			recipe: RecipePaths::resolve(named, pawn_class)?,
			dec,
		})
	}
}

#[derive(Clone, Default)]
pub(super) struct PawnBaseline {
	pub(super) life_state: u32,
	team: u8,
	flags: u32,
	move_type: u64,
	cell: [f32; 3],
	pos: [f32; 3],
	duck_amount: f32,
	is_walking: bool,
	is_defusing: bool,
	is_scoped: bool,
	flash_duration: f32,
	flash_max_alpha: f32,
	pub(super) active_weapon_handle: Option<u32>,
}

impl PawnBaseline {
	pub(super) fn from_fields(schema: &Schema, pp: &PawnPaths, fields: &[FieldValue]) -> Result<Self> {
		let d = &pp.dec;
		let mut base = Self::default();
		for f in fields {
			match f.path {
				p if p == pp.life_state => base.life_state = decode_u32_with(d.life_state, schema, &f.value)?,
				p if p == pp.team => base.team = decode_u32_with(d.team, schema, &f.value)? as u8,
				p if p == pp.flags => base.flags = decode_u32_with(d.flags, schema, &f.value)?,
				p if p == pp.move_type => base.move_type = decode_u64_with(d.move_type, schema, &f.value)?,
				p if p == pp.cell_x => base.cell[0] = decode_u32_with(d.cell_x, schema, &f.value)? as f32,
				p if p == pp.cell_y => base.cell[1] = decode_u32_with(d.cell_y, schema, &f.value)? as f32,
				p if p == pp.cell_z => base.cell[2] = decode_u32_with(d.cell_z, schema, &f.value)? as f32,
				p if p == pp.pos_x => base.pos[0] = decode_f32_with(d.pos_x, schema, &f.value)?,
				p if p == pp.pos_y => base.pos[1] = decode_f32_with(d.pos_y, schema, &f.value)?,
				p if p == pp.pos_z => base.pos[2] = decode_f32_with(d.pos_z, schema, &f.value)?,
				p if p == pp.duck_amount => base.duck_amount = decode_f32_with(d.duck_amount, schema, &f.value)?,
				p if p == pp.is_walking => base.is_walking = decode_u32_with(d.is_walking, schema, &f.value)? != 0,
				p if p == pp.is_defusing => base.is_defusing = decode_u32_with(d.is_defusing, schema, &f.value)? != 0,
				p if p == pp.is_scoped => base.is_scoped = decode_u32_with(d.is_scoped, schema, &f.value)? != 0,
				p if p == pp.flash_duration => {
					base.flash_duration = decode_f32_with(d.flash_duration, schema, &f.value)?
				}
				p if p == pp.flash_max_alpha => {
					base.flash_max_alpha = decode_f32_with(d.flash_max_alpha, schema, &f.value)?;
				}
				p if p == pp.active_weapon => {
					base.active_weapon_handle = field_ops::read_entity_handle(&f.value).map(|(h, _)| h);
				}
				_ => {}
			}
		}
		Ok(base)
	}
}

pub(super) struct PawnState {
	pub(super) life_state: u32,
	pub(super) team: u8,
	pub(super) flags: u32,
	pub(super) move_type: u64,
	pub(super) eye_pitch: f32,
	pub(super) eye_yaw: f32,
	pub(super) rotation_yaw: f32,
	pub(super) prev_rotation_yaw: f32,
	pub(super) rotation_init: bool,
	pub(super) vel: [f32; 3],
	cell: [f32; 3],
	pos: [f32; 3],
	prev_origin: [f32; 3],
	origin_init: bool,
	pub(super) duck_amount: f32,
	pub(super) is_walking: bool,
	pub(super) is_defusing: bool,
	pub(super) is_scoped: bool,
	flash_duration: f32,
	pub(super) flash_max_alpha: f32,
	pub(super) flash_remaining: f32,
	pub(super) active_weapon_handle: Option<u32>,
	pub(super) active_weapon_entity: Option<i32>,
	pub(super) deploying: bool,
	pub(super) deploy_just_started: bool,
	deploy_ticks: u32,
	pub(super) drop_state: Option<(f32, f32)>,
	last_ag2_action: SymbolId,
	last_ag2_weapon_type: SymbolId,
	pub(super) prev_move_type_id: Option<SymbolId>,
	pub(super) loco_history: [([f32; 2], f32); 8],
	pub(super) loco_hist_len: usize,
	pub(super) loco_hist_pos: usize,
	pub(super) loco_action: SymbolId,
	pub(super) loco_ticks: u64,
	pub(super) loco_since: u64,
	pub(super) loco_armed: bool,
	pub(super) plant_dir: SymbolId,
	pub(super) plant_from: f32,
	pub(super) last_ground_z: f32,
	pub(super) ground_z_init: bool,
	pub(super) ladder_cycle: f32,
	pub(super) prev_move_dir: SymbolId,
	pub(super) land_timer: f32,
	pub(super) flinch_head_type: SymbolId,
	pub(super) flinch_head_timer: f32,
	pub(super) flinch_head_restart: bool,
	pub(super) flinch_body_type: SymbolId,
	pub(super) flinch_body_timer: f32,
	pub(super) flinch_body_restart: bool,
	pub(super) flinch_fire_timer: f32,
	instance: Ag2Instance,
	pub(super) slots: PawnRecipeSlots,
	pub(super) sent_sec_handle: Option<u32>,
	pub(super) ser_context_iter: i32,
	cam_ducking: bool,
	pub(super) cam_duck_view: f32,
	pub(super) cam_duck_root: f32,
	pub(super) cam_plant_view: f32,
	pub(super) sent_cam: Option<[f32; 4]>,
}

impl PawnState {
	pub(super) fn new(base: &PawnBaseline, bundle: &Ag2Bundle, syms: &Ag2Symbols) -> Self {
		let raw_handle = base.active_weapon_handle;
		Self {
			life_state: base.life_state,
			team: base.team,
			flags: base.flags,
			move_type: base.move_type,
			eye_pitch: 0.0,
			eye_yaw: 0.0,
			rotation_yaw: 0.0,
			prev_rotation_yaw: 0.0,
			rotation_init: false,
			vel: [0.0; 3],
			cell: base.cell,
			pos: base.pos,
			prev_origin: [0.0; 3],
			origin_init: false,
			duck_amount: base.duck_amount,
			is_walking: base.is_walking,
			is_defusing: base.is_defusing,
			is_scoped: base.is_scoped,
			flash_duration: base.flash_duration,
			flash_max_alpha: base.flash_max_alpha,
			flash_remaining: 0.0,
			active_weapon_handle: raw_handle,
			active_weapon_entity: raw_handle
				.and_then(|h| field_ops::parse_entity_handle(u64::from(h)))
				.map(|(_, idx)| idx),
			deploying: false,
			deploy_just_started: false,
			deploy_ticks: 0,
			drop_state: None,
			last_ag2_action: syms.action_idle,
			last_ag2_weapon_type: syms.weapon_knife,
			prev_move_type_id: None,
			loco_history: [([0.0, 0.0], 0.0); 8],
			loco_hist_len: 0,
			loco_hist_pos: 0,
			loco_action: syms.empty,
			loco_ticks: 0,
			loco_since: 0,
			loco_armed: false,
			plant_dir: syms.dir_n,
			plant_from: 0.0,
			last_ground_z: 0.0,
			ground_z_init: false,
			ladder_cycle: 0.0,
			prev_move_dir: syms.dir_n,
			land_timer: 0.0,
			flinch_head_type: syms.empty,
			flinch_head_timer: 0.0,
			flinch_head_restart: false,
			flinch_body_type: syms.empty,
			flinch_body_timer: 0.0,
			flinch_body_restart: false,
			flinch_fire_timer: 0.0,
			instance: Ag2Instance::new(bundle),
			slots: PawnRecipeSlots::default(),
			sent_sec_handle: None,
			ser_context_iter: 1,
			cam_ducking: false,
			cam_duck_view: 0.0,
			cam_duck_root: 0.0,
			cam_plant_view: 0.0,
			sent_cam: None,
		}
	}

	fn reset_loco(&mut self, syms: &Ag2Symbols) {
		self.loco_hist_len = 0;
		self.loco_hist_pos = 0;
		self.loco_action = syms.empty;
		self.loco_ticks = 0;
		self.loco_since = 0;
		self.loco_armed = false;
		self.plant_dir = syms.dir_n;
		self.plant_from = 0.0;
	}

	pub(super) fn world_origin(&self) -> [f32; 3] {
		[
			self.cell[0] * CELL_SIZE_UNITS + self.pos[0],
			self.cell[1] * CELL_SIZE_UNITS + self.pos[1],
			self.cell[2] * CELL_SIZE_UNITS + self.pos[2],
		]
	}

	fn reset_cam_dead(&mut self) {
		self.cam_ducking = false;
		self.cam_duck_view = 0.0;
		self.cam_duck_root = 0.0;
		self.cam_plant_view = 0.0;
	}

	pub(super) fn cam_values(&self) -> [f32; 4] {
		[
			self.cam_duck_view,
			self.cam_duck_root,
			self.cam_plant_view,
			if self.life_state != 0 { 0.0 } else { 1.0 },
		]
	}

	pub(super) fn advance_timers(&mut self, dt: f32, syms: &Ag2Symbols) {
		self.flinch_head_restart = false;
		self.flinch_body_restart = false;
		if self.flinch_head_timer > 0.0 {
			self.flinch_head_timer -= dt;
			if self.flinch_head_timer <= 0.0 {
				self.flinch_head_type = syms.empty;
			}
		}
		if self.flinch_body_timer > 0.0 {
			self.flinch_body_timer -= dt;
			if self.flinch_body_timer <= 0.0 {
				self.flinch_body_type = syms.empty;
			}
		}
		if self.flinch_fire_timer > 0.0 {
			self.flinch_fire_timer = (self.flinch_fire_timer - dt).max(0.0);
		}
		if self.flash_remaining > 0.0 {
			self.flash_remaining = (self.flash_remaining - dt).max(0.0);
		}
		if self.land_timer > 0.0 {
			self.land_timer = (self.land_timer - dt).max(0.0);
		}
	}

	pub(super) fn step_camera(&mut self, cam_ticks: u32, planting: bool) {
		for _ in 0..cam_ticks {
			self.cam_duck_view = step_toward(
				self.cam_duck_view,
				if self.cam_ducking { DUCK_VIEW } else { 0.0 },
				DUCK_RATE,
			);
			self.cam_duck_root = step_toward(self.cam_duck_root, 0.0, DUCK_RATE);
			self.cam_plant_view = step_toward(self.cam_plant_view, if planting { PLANT_VIEW } else { 0.0 }, PLANT_RATE);
		}
	}

	pub(super) fn emit_cam_delta(&mut self, pp: &PawnPaths, is_create: bool, out: &mut Vec<FieldValue>) {
		let cam_paths = [pp.duck_view, pp.duck_root, pp.bomb_plant_view, pp.anim_graph_enabled];
		let cam_now = self.cam_values();
		if is_create || self.sent_cam != Some(cam_now) {
			let prev_cam = self.sent_cam.unwrap_or([f32::NAN; 4]);
			for ((path, val), prev) in cam_paths.into_iter().zip(cam_now).zip(prev_cam) {
				if is_create || val != prev {
					out.push(FieldValue {
						path,
						value: if path == pp.anim_graph_enabled {
							Bits::bit(val != 0.0)
						} else {
							Bits::f32(val)
						},
					});
				}
			}
			self.sent_cam = Some(cam_now);
		}
	}

	/// Evaluates one alive pawn tick (teleport check, AG2 graph step, recipe delta, particle/mag-drop outputs).
	#[allow(clippy::too_many_arguments)]
	pub(super) fn step_alive_ag2(
		&mut self,
		active_wpn: Option<&mut WeaponState>,
		pp: &PawnPaths,
		bundle: &Ag2Bundle,
		syms: &Ag2Symbols,
		server_tick: u32,
		dt: f32,
		is_create: bool,
		scratch: &mut RecipeScratch,
		pawn_out: &mut Vec<FieldValue>,
		timings: &mut StageTimings,
	) -> Result<(bool, Vec<FiredParticle>, Option<i32>)> {
		let cur_origin = self.world_origin();
		if self.origin_init {
			let dx = cur_origin[0] - self.prev_origin[0] - self.vel[0] * dt;
			let dy = cur_origin[1] - self.prev_origin[1] - self.vel[1] * dt;
			let dz = cur_origin[2] - self.prev_origin[2] - self.vel[2] * dt;
			if libm::sqrtf(dx * dx + dy * dy + dz * dz) > TELEPORT_RESET_DIST {
				self.instance.reset();
				self.reset_loco(syms);
				self.deploying = false;
				self.deploy_just_started = false;
				self.drop_state = None;
			}
		}
		self.prev_origin = cur_origin;
		self.origin_init = true;

		let mut active_wpn = active_wpn;
		if let Some(w) = active_wpn.as_deref_mut()
			&& w.deploy_state_this_tick
		{
			w.deploy_state_this_tick = false;
			if !is_create && !self.deploying && w.action.action == syms.action_idle {
				self.deploying = true;
				self.deploy_ticks = 0;
				self.deploy_just_started = true;
			}
		}
		let state_driven = active_wpn.as_deref().is_some_and(|w| w.reports_anim_state);

		if let Some(w) = active_wpn.as_deref_mut()
			&& std::mem::take(&mut w.deploy_end_this_tick)
		{
			self.deploying = false;
			self.deploy_just_started = false;
		}

		let (mut inputs, action_sym, action_started, weapon_type_sym, weapon_cat_sym, in_place_fire) =
			build_ag2_inputs(self, active_wpn.as_deref(), syms, dt);

		if self.instance.epoch == 0 && action_sym == syms.action_deploy {
			inputs.set_id(syms.ctrl.action, syms.action_idle);
			inputs.set_bool(syms.ctrl.action_reset, false);
			let _ = self.instance.step(bundle, syms, &inputs, 0.0)?;
			inputs.set_id(syms.ctrl.action, action_sym);
			inputs.set_bool(syms.ctrl.action_reset, action_started);
		}

		// Re-entering the same action (quick-switch deploy or repeated shot) requires a zero-time idle tick.
		if action_started && action_sym != syms.action_idle && self.last_ag2_action == action_sym && !in_place_fire {
			inputs.set_id(syms.ctrl.weapon_type, self.last_ag2_weapon_type);
			if action_sym == syms.action_deploy {
				inputs.set_id(syms.ctrl.weapon_category, syms.empty);
			}
			inputs.set_id(syms.ctrl.action, syms.action_idle);
			let _ = self.instance.step(bundle, syms, &inputs, 0.0)?;
			inputs.set_id(syms.ctrl.weapon_type, weapon_type_sym);
			inputs.set_id(syms.ctrl.weapon_category, weapon_cat_sym);
			inputs.set_id(syms.ctrl.action, action_sym);
		}
		self.last_ag2_action = action_sym;
		self.last_ag2_weapon_type = weapon_type_sym;

		let t_eval = Timer::start();
		let output = self.instance.step(bundle, syms, &inputs, dt)?;
		timings.add_ag2_eval(t_eval);
		if self.deploying {
			let just_started = self.deploy_just_started;
			self.deploy_ticks = self.deploy_ticks.saturating_add(1);
			self.deploy_just_started = false;
			if !state_driven
				&& ((!just_started && clip_kind_finished(output.recipe.as_ref(), syms, ClipKind::Draw))
					|| self.deploy_ticks >= DEPLOY_MAX_TICKS)
			{
				self.deploying = false;
			}
		}
		if let Some(w) = active_wpn.as_deref_mut()
			&& !w.action.reset_this_tick
		{
			let done_kind = if w.action.action == syms.action_reload && !w.in_reload {
				Some(ClipKind::Reload)
			} else if w.action.action == syms.action_attack
				&& (w.action.attack_type == syms.attack_gun_primaryfire
					|| w.action.attack_type == syms.attack_gun_secondaryfire)
			{
				Some(ClipKind::Shoot)
			} else {
				None
			};
			if let Some(kind) = done_kind
				&& clip_kind_finished(output.recipe.as_ref(), syms, kind)
			{
				w.action = WeaponAction::idle(syms);
			}
		}
		let recipe_emitted = if let Some(ref recipe) = output.recipe {
			let t_rec = Timer::start();
			self.slots
				.emit_delta(&pp.recipe, recipe, server_tick, is_create, scratch, pawn_out)?;
			timings.add_recipe_encode(t_rec);
			true
		} else {
			false
		};

		let mag_drop = if let Some(w) = active_wpn
			&& let Some((rem, bone_token)) = w.action.pending_mag_drop
			&& rem <= 1e-5
		{
			w.action.pending_mag_drop = None;
			w.action.mag_dropped_this_reload = true;
			Some(bone_token)
		} else {
			None
		};

		Ok((recipe_emitted, output.particles, mag_drop))
	}

	pub(super) fn decode_fields(
		&mut self,
		schema: &Schema,
		pp: &PawnPaths,
		fields: &[FieldValue],
		is_create: bool,
	) -> Result<()> {
		let d = &pp.dec;
		let prev_duck_amount = self.duck_amount;
		for f in fields {
			match f.path {
				p if p == pp.life_state => self.life_state = decode_u32_with(d.life_state, schema, &f.value)?,
				p if p == pp.team => self.team = decode_u32_with(d.team, schema, &f.value)? as u8,
				p if p == pp.flags => self.flags = decode_u32_with(d.flags, schema, &f.value)?,
				p if p == pp.move_type => self.move_type = decode_u64_with(d.move_type, schema, &f.value)?,
				p if p == pp.eye_angles => {
					if let Value::Vec3(ang) = d.eye_angles.decode(&mut f.value.reader(), &schema.qf)? {
						self.eye_pitch = ang[0];
						self.eye_yaw = ang[1];
					}
				}
				p if p == pp.rotation => {
					if let Value::Vec3(ang) = d.rotation.decode(&mut f.value.reader(), &schema.qf)? {
						self.rotation_yaw = ang[1];
						if !self.rotation_init {
							self.prev_rotation_yaw = ang[1];
							self.rotation_init = true;
						}
					}
				}
				p if p == pp.vel_x => self.vel[0] = decode_f32_with(d.vel_x, schema, &f.value)?,
				p if p == pp.vel_y => self.vel[1] = decode_f32_with(d.vel_y, schema, &f.value)?,
				p if p == pp.vel_z => self.vel[2] = decode_f32_with(d.vel_z, schema, &f.value)?,
				p if p == pp.cell_x => self.cell[0] = decode_u32_with(d.cell_x, schema, &f.value)? as f32,
				p if p == pp.cell_y => self.cell[1] = decode_u32_with(d.cell_y, schema, &f.value)? as f32,
				p if p == pp.cell_z => self.cell[2] = decode_u32_with(d.cell_z, schema, &f.value)? as f32,
				p if p == pp.pos_x => self.pos[0] = decode_f32_with(d.pos_x, schema, &f.value)?,
				p if p == pp.pos_y => self.pos[1] = decode_f32_with(d.pos_y, schema, &f.value)?,
				p if p == pp.pos_z => self.pos[2] = decode_f32_with(d.pos_z, schema, &f.value)?,
				p if p == pp.duck_amount => self.duck_amount = decode_f32_with(d.duck_amount, schema, &f.value)?,
				p if p == pp.is_walking => self.is_walking = decode_u32_with(d.is_walking, schema, &f.value)? != 0,
				p if p == pp.is_defusing => self.is_defusing = decode_u32_with(d.is_defusing, schema, &f.value)? != 0,
				p if p == pp.is_scoped => self.is_scoped = decode_u32_with(d.is_scoped, schema, &f.value)? != 0,
				p if p == pp.flash_duration => {
					self.flash_duration = decode_f32_with(d.flash_duration, schema, &f.value)?;
					self.flash_remaining = self.flash_duration.max(0.0);
				}
				p if p == pp.flash_max_alpha => {
					self.flash_max_alpha = decode_f32_with(d.flash_max_alpha, schema, &f.value)?;
				}
				p if p == pp.active_weapon => {
					let prev_entity = self.active_weapon_entity;
					match field_ops::read_entity_handle(&f.value) {
						Some((handle, idx)) => {
							self.active_weapon_handle = Some(handle);
							self.active_weapon_entity = Some(idx);
							if !is_create && prev_entity != Some(idx) {
								self.deploying = true;
								self.deploy_just_started = true;
								self.deploy_ticks = 0;
							}
						}
						None => {
							self.active_weapon_handle = None;
							self.active_weapon_entity = None;
							self.deploying = false;
							self.deploy_just_started = false;
						}
					}
				}
				_ => {}
			}
		}
		if self.life_state != 0 {
			self.reset_cam_dead();
		} else if is_create {
			self.cam_ducking = self.duck_amount >= 1.0;
			self.cam_duck_view = DUCK_VIEW * self.duck_amount;
		} else {
			let ducking = if self.duck_amount > prev_duck_amount || self.duck_amount >= 1.0 {
				true
			} else if self.duck_amount < prev_duck_amount || self.duck_amount <= 0.0 {
				false
			} else {
				self.cam_ducking
			};
			if ducking != self.cam_ducking && (self.flags & FL_ONGROUND) == 0 {
				self.cam_duck_root += if ducking { -AIR_ROOT } else { AIR_ROOT };
			}
			self.cam_ducking = ducking;
		}
		Ok(())
	}

	pub(super) fn clear_dead_state(&mut self, syms: &Ag2Symbols) {
		self.flinch_head_type = syms.empty;
		self.flinch_head_timer = 0.0;
		self.flinch_head_restart = false;
		self.flinch_body_type = syms.empty;
		self.flinch_body_timer = 0.0;
		self.flinch_body_restart = false;
		self.flinch_fire_timer = 0.0;
		self.flash_remaining = 0.0;
		self.land_timer = 0.0;
		self.deploying = false;
		self.deploy_just_started = false;
		self.deploy_ticks = 0;
		self.drop_state = None;
		self.last_ag2_action = syms.action_idle;
		self.origin_init = false;
		self.reset_loco(syms);
		self.instance.reset();
	}
}

fn clip_kind_finished(recipe: Option<&PoseRecipe>, syms: &Ag2Symbols, kind: ClipKind) -> bool {
	let Some(recipe) = recipe else {
		return true;
	};
	for task in &recipe.tasks {
		if let PoseTask::Sample {
			resource_idx,
			time_norm,
		} = *task
			&& syms.clip_kind(resource_idx) == kind
			&& time_norm < 0.999
		{
			return false;
		}
	}
	true
}
