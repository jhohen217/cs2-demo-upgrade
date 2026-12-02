use crate::codec::{Bits, Command, EntityClasses, Entry, FieldValue, Path, Schema, Value};
use crate::convert::field_ops;
use crate::convert::schema_map::{NamedSchema, SchemaMapper};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};

// `WPN_ANIMSTATE_*` values from CS2 1.40.8.9 client schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum WeaponState {
	Dropped = 1,
	Holstered = 10,
	Deploy = 11,
	Idle = 50,
	Shoot = 100,
	ShootSecondary = 101,
	PullPin = 200,
	GrenadeReady = 201,
	Throw = 202,
	C4Plant = 300,
	KnifePrimaryHit = 500,
	KnifePrimaryMiss = 501,
	KnifeSecondaryHit = 502,
	KnifeSecondaryMiss = 503,
	Reload = 800,
	ReloadOutro = 801,
	Inspect = 1000,
}

impl WeaponState {
	pub(super) fn as_u32(self) -> u32 {
		self as u32
	}
}

const INVALID_OWNER_HANDLE: u32 = 0xFF_FFFF;
const INSPECT_BUTTON_MASK: u64 = 1 << 35;
const INSPECT_DEPLOY_DELAY_TICKS: u32 = 15;

// Empirical transition durations from native 14089-era demos (ticks at 64 Hz).
const SHOT_DURATION_TICKS: u32 = 42;
const KNIFE_DURATION_TICKS: u32 = 61;
const PIN_DURATION_TICKS: u32 = 49;
const GUN_IDLE_LEAD_TICKS: u32 = 7;
const OTHER_IDLE_LEAD_TICKS: u32 = 13;
const DEFAULT_DEPLOY_TICKS: u32 = 51;
const MAX_USEFUL_ATTACK_DELTA_TICKS: u32 = 512;
const TICK_INTERVAL_SECS: f32 = 1.0 / 64.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WeaponKind {
	Gun,
	ShellLoadingGun,
	Knife,
	Grenade,
	C4,
}

#[derive(Default, Clone, Debug)]
struct TickInputs {
	active: Option<bool>,
	owned: Option<bool>,
	shot: bool,
	fire_event: Option<u32>,
	next_primary_attack: Option<u32>,
	pin_pulled: Option<bool>,
	thrown: bool,
	in_reload: Option<bool>,
	clip_changed: bool,
	hand_switched: bool,
	inspect_pressed: bool,
	// Pre-14089 classes with `m_nFireSequenceStartTimeChange` only attack when it updates.
	attack_suppressed: bool,
	arming: Option<bool>,
}

#[derive(Default, Clone, Debug)]
struct WeaponStateMachine {
	state: Option<WeaponState>,
	started_tick: u32,
	owned: bool,
	active: bool,
	pin_pulled: bool,
	in_reload: bool,
	arming: bool,
	fire_event: u32,
	scheduled: Option<(u32, WeaponState)>,
	reload_end_tick: u32,
}

impl WeaponStateMachine {
	fn transition(&mut self, tick: u32, state: WeaponState, next: Option<(u32, WeaponState)>) -> Option<WeaponState> {
		self.state = Some(state);
		self.started_tick = tick;
		self.scheduled = next;
		Some(state)
	}

	fn step(&mut self, tick: u32, kind: WeaponKind, input: &TickInputs) -> Option<WeaponState> {
		let mut emitted = None;

		if let Some((due_tick, next_state)) = self.scheduled
			&& tick >= due_tick
		{
			emitted = self.transition(tick, next_state, None);
		}

		let was_owned = self.owned;
		if let Some(owned) = input.owned {
			self.owned = owned;
		}
		let attack_delta = input
			.next_primary_attack
			.map(|doubled| (doubled / 2).saturating_sub(tick));
		let was_active = self.active;
		if let Some(active) = input.active {
			self.active = active;
		}
		if let Some(fire_event) = input.fire_event {
			self.fire_event = fire_event;
		}

		if was_owned && !self.owned {
			self.active = false;
			emitted = self.transition(tick, WeaponState::Dropped, None);
		} else if (self.owned && !was_owned && !self.active && self.state == Some(WeaponState::Dropped))
			|| (was_active && !self.active)
		{
			emitted = self.transition(tick, WeaponState::Holstered, None);
		} else if self.active && (!was_active || input.hand_switched) {
			let lead = match kind {
				WeaponKind::Gun | WeaponKind::ShellLoadingGun => GUN_IDLE_LEAD_TICKS,
				_ => OTHER_IDLE_LEAD_TICKS,
			};
			let deploy_ticks = attack_delta
				.filter(|&d| d > lead && d <= MAX_USEFUL_ATTACK_DELTA_TICKS)
				.map_or(DEFAULT_DEPLOY_TICKS, |d| d - lead);
			emitted = self.transition(
				tick,
				WeaponState::Deploy,
				Some((tick + deploy_ticks, WeaponState::Idle)),
			);
		} else if self.active {
			emitted = self.step_active(tick, kind, input, attack_delta).or(emitted);
		}

		if input.inspect_pressed && self.active && self.started_tick != tick {
			match self.state {
				Some(WeaponState::Idle) => {
					emitted = self.transition(tick, WeaponState::Inspect, None);
				}
				Some(WeaponState::Deploy) if tick >= self.started_tick + INSPECT_DEPLOY_DELAY_TICKS => {
					emitted = self.transition(tick, WeaponState::Inspect, None);
				}
				Some(WeaponState::Deploy) => {
					self.scheduled = Some((self.started_tick + INSPECT_DEPLOY_DELAY_TICKS, WeaponState::Inspect));
				}
				_ => {}
			}
		}

		if let Some(in_reload) = input.in_reload {
			self.in_reload = in_reload;
		}
		if let Some(pin) = input.pin_pulled {
			self.pin_pulled = pin;
		}
		if let Some(arming) = input.arming {
			self.arming = arming;
		}
		emitted
	}

	fn step_active(
		&mut self,
		tick: u32,
		kind: WeaponKind,
		input: &TickInputs,
		attack_delta: Option<u32>,
	) -> Option<WeaponState> {
		match kind {
			WeaponKind::Knife if self.state != Some(WeaponState::Deploy) && !input.attack_suppressed => {
				let attack = match (input.shot, attack_delta) {
					(true, Some(24..=26)) => Some(WeaponState::KnifePrimaryMiss),
					(true, Some(30..=33)) => Some(WeaponState::KnifePrimaryHit),
					(false, Some(61..=65)) => Some(WeaponState::KnifeSecondaryMiss),
					(false, Some(68..=71)) => Some(WeaponState::KnifeSecondaryHit),
					_ => None,
				};
				attack.and_then(|st| self.transition(tick, st, Some((tick + KNIFE_DURATION_TICKS, WeaponState::Idle))))
			}
			WeaponKind::Knife => None,
			WeaponKind::Gun | WeaponKind::ShellLoadingGun => {
				let mut emitted = None;
				if input.shot {
					let state = if self.fire_event == 1 {
						WeaponState::ShootSecondary
					} else {
						WeaponState::Shoot
					};
					emitted = self.transition(tick, state, Some((tick + SHOT_DURATION_TICKS, WeaponState::Idle)));
				}
				let reload_started = input.in_reload == Some(true) && !self.in_reload;
				let reload_ended = input.in_reload == Some(false) && self.in_reload;
				if reload_started {
					let ticks = attack_delta
						.filter(|&d| d > GUN_IDLE_LEAD_TICKS && d <= MAX_USEFUL_ATTACK_DELTA_TICKS)
						.map_or(DEFAULT_DEPLOY_TICKS, |d| d - GUN_IDLE_LEAD_TICKS);
					self.reload_end_tick = tick + ticks;
					emitted = self.transition(tick, WeaponState::Reload, None);
				} else if self.state == Some(WeaponState::Reload)
					&& (reload_ended || (input.clip_changed && kind == WeaponKind::Gun))
				{
					let ends = self.reload_end_tick.max(tick + 1);
					emitted = self.transition(tick, WeaponState::ReloadOutro, Some((ends, WeaponState::Idle)));
				} else if reload_ended && self.state != Some(WeaponState::ReloadOutro) {
					emitted = self.transition(tick, WeaponState::Idle, None);
				}
				emitted
			}
			WeaponKind::Grenade => {
				if input.thrown {
					self.transition(tick, WeaponState::Throw, None)
				} else if let Some(pin) = input.pin_pulled {
					if pin && !self.pin_pulled {
						self.transition(
							tick,
							WeaponState::PullPin,
							Some((tick + PIN_DURATION_TICKS, WeaponState::GrenadeReady)),
						)
					} else if !pin && self.pin_pulled && self.state != Some(WeaponState::Throw) {
						self.transition(tick, WeaponState::Idle, None)
					} else {
						None
					}
				} else {
					None
				}
			}
			WeaponKind::C4 => match input.arming {
				Some(true) if !self.arming => self.transition(tick, WeaponState::C4Plant, None),
				Some(false) if self.arming => self.transition(tick, WeaponState::Idle, None),
				_ => None,
			},
		}
	}
}

#[derive(Clone, Copy)]
enum WeaponInputField {
	Owner,
	LastShotTime,
	FireEvent,
	NextPrimaryAttack,
	PinPulled,
	ThrowTime,
	InReload,
	Clip1,
	FireSequenceChange,
	StartedArming,
}

fn classify_weapon_field(leaf: &str) -> Option<WeaponInputField> {
	Some(match leaf {
		"m_hOwnerEntity" => WeaponInputField::Owner,
		"m_fLastShotTime" => WeaponInputField::LastShotTime,
		"m_ePlayerFireEvent" => WeaponInputField::FireEvent,
		"m_nNextPrimaryAttackTick" => WeaponInputField::NextPrimaryAttack,
		"m_bPinPulled" => WeaponInputField::PinPulled,
		"m_fThrowTime" => WeaponInputField::ThrowTime,
		"m_bInReload" => WeaponInputField::InReload,
		"m_iClip1" => WeaponInputField::Clip1,
		"m_nFireSequenceStartTimeChange" => WeaponInputField::FireSequenceChange,
		"m_bStartedArming" => WeaponInputField::StartedArming,
		_ => return None,
	})
}

#[derive(Clone, Copy)]
struct PawnInputPaths {
	active_weapon: Path,
	hand_switch: Option<Path>,
	buttons: Option<Path>,
}

#[derive(Clone, Copy)]
struct TargetAnimPaths {
	state: Path,
	timestamp: Path,
}

// Tracks pre-14089 weapon/pawn state and synthesizes 14089 `m_iWeaponGameplayAnimState` + timestamps.
pub(super) struct WeaponAnimTracker<'a> {
	source_schema: &'a Schema,
	source_named: &'a NamedSchema,
	target_named: &'a NamedSchema,
	weapon_kinds: BTreeMap<u32, Option<WeaponKind>>,
	has_fire_seq_change: BTreeMap<u32, bool>,
	field_cache: HashMap<(u32, Path), Option<WeaponInputField>>,
	pawn_paths: BTreeMap<u32, Option<PawnInputPaths>>,
	target_paths: BTreeMap<u32, Option<TargetAnimPaths>>,
	pawn_active_weapon: BTreeMap<i32, i32>,
	pawn_inspect_held: BTreeMap<i32, bool>,
	live_kinds: BTreeMap<i32, WeaponKind>,
	machines: BTreeMap<i32, WeaponStateMachine>,
}

impl<'a> WeaponAnimTracker<'a> {
	pub(super) fn new(source_schema: &'a Schema, source_named: &'a NamedSchema, target_named: &'a NamedSchema) -> Self {
		Self {
			source_schema,
			source_named,
			target_named,
			weapon_kinds: BTreeMap::new(),
			has_fire_seq_change: BTreeMap::new(),
			field_cache: HashMap::new(),
			pawn_paths: BTreeMap::new(),
			target_paths: BTreeMap::new(),
			pawn_active_weapon: BTreeMap::new(),
			pawn_inspect_held: BTreeMap::new(),
			live_kinds: BTreeMap::new(),
			machines: BTreeMap::new(),
		}
	}

	fn classify_class(&mut self, class_id: u32) -> Option<WeaponKind> {
		let source_schema = self.source_schema;
		let source_named = self.source_named;
		*self.weapon_kinds.entry(class_id).or_insert_with(|| {
			let name = source_schema.class_name(class_id);
			if name.ends_with("Projectile")
				|| source_named
					.find_path(class_id, &["m_nNextPrimaryAttackTick"])
					.is_none()
			{
				return None;
			}
			Some(if name == "CC4" {
				WeaponKind::C4
			} else if name.contains("Knife") {
				WeaponKind::Knife
			} else if source_named.find_path(class_id, &["m_bPinPulled"]).is_some() {
				WeaponKind::Grenade
			} else if matches!(name, "CWeaponNOVA" | "CWeaponSawedoff" | "CWeaponXM1014") {
				WeaponKind::ShellLoadingGun
			} else {
				WeaponKind::Gun
			})
		})
	}

	fn pawn_input_paths(&mut self, class_id: u32) -> Option<PawnInputPaths> {
		let source_named = self.source_named;
		*self.pawn_paths.entry(class_id).or_insert_with(|| {
			let active_weapon = source_named.find_path(class_id, &["m_pWeaponServices", "m_hActiveWeapon"])?;
			Some(PawnInputPaths {
				active_weapon,
				hand_switch: source_named.find_path(class_id, &["m_fSwitchedHandednessTime"]),
				buttons: source_named.find_path(class_id, &["m_pMovementServices", "m_nButtonDownMaskPrev"]),
			})
		})
	}

	fn target_anim_paths(&mut self, target_class: u32) -> Option<TargetAnimPaths> {
		let target_named = self.target_named;
		*self.target_paths.entry(target_class).or_insert_with(|| {
			Some(TargetAnimPaths {
				state: target_named.find_path(target_class, &["m_iWeaponGameplayAnimState"])?,
				timestamp: target_named.find_path(target_class, &["m_flWeaponGameplayAnimStateTimestamp"])?,
			})
		})
	}

	pub(super) fn observe_packet(
		&mut self,
		entries: &[Entry],
		classes: &EntityClasses,
		server_tick: u32,
	) -> Result<Vec<i32>> {
		let mut inputs: BTreeMap<i32, TickInputs> = BTreeMap::new();
		self.observe_pawns(entries, classes, &mut inputs)?;
		self.observe_weapons(entries, classes, &mut inputs)?;

		for (&entity_index, machine) in &self.machines {
			if machine.scheduled.is_some_and(|(due, _)| server_tick >= due) {
				inputs.entry(entity_index).or_default();
			}
		}

		let mut restarted = Vec::new();
		for (entity_index, tick_input) in inputs {
			let Some(&kind) = self.live_kinds.get(&entity_index) else {
				continue;
			};
			let Some(machine) = self.machines.get_mut(&entity_index) else {
				continue;
			};
			if machine.step(server_tick, kind, &tick_input).is_some() {
				restarted.push(entity_index);
			}
		}
		Ok(restarted)
	}

	fn observe_pawns(
		&mut self,
		entries: &[Entry],
		classes: &EntityClasses,
		inputs: &mut BTreeMap<i32, TickInputs>,
	) -> Result<()> {
		for entry in entries {
			let (class_id, fields) = match &entry.command {
				Command::Create { class_id, fields, .. } => (*class_id, fields),
				Command::Update { fields, .. } => (classes.get(entry.index).expect("update of live entity"), fields),
				Command::Delete | Command::Leave => {
					self.pawn_active_weapon.remove(&entry.index);
					self.pawn_inspect_held.remove(&entry.index);
					continue;
				}
				Command::UpdateNoFields { .. } => continue,
			};

			let Some(paths) = self.pawn_input_paths(class_id) else {
				continue;
			};

			if let Some(fv) = fields.iter().find(|f| f.path == paths.active_weapon) {
				let now_active = field_ops::read_entity_handle_index(&fv.value);
				let prev_active = self.pawn_active_weapon.get(&entry.index).copied();
				if prev_active != now_active {
					if let Some(old_weapon) = prev_active {
						inputs.entry(old_weapon).or_default().active = Some(false);
					}
					if let Some(new_weapon) = now_active {
						inputs.entry(new_weapon).or_default().active = Some(true);
						self.pawn_active_weapon.insert(entry.index, new_weapon);
					} else {
						self.pawn_active_weapon.remove(&entry.index);
					}
				}
			}

			if let Some(hand_path) = paths.hand_switch
				&& let Some(fv) = fields.iter().find(|f| f.path == hand_path)
				&& matches!(
					field_ops::decode_value(self.source_schema, class_id, &fv.path, &fv.value)?,
					Value::F32(t) if t > 0.0
				)
				&& let Some(&weapon) = self.pawn_active_weapon.get(&entry.index)
			{
				inputs.entry(weapon).or_default().hand_switched = true;
			}

			if let Some(button_path) = paths.buttons
				&& let Some(fv) = fields.iter().find(|f| f.path == button_path)
			{
				let held = matches!(
					field_ops::decode_value(self.source_schema, class_id, &fv.path, &fv.value)?,
					Value::U64(mask) if mask & INSPECT_BUTTON_MASK != 0
				);
				let was_held = self.pawn_inspect_held.insert(entry.index, held).unwrap_or(false);
				if held
					&& !was_held
					&& let Some(&weapon) = self.pawn_active_weapon.get(&entry.index)
				{
					inputs.entry(weapon).or_default().inspect_pressed = true;
				}
			}
		}
		Ok(())
	}

	fn observe_weapons(
		&mut self,
		entries: &[Entry],
		classes: &EntityClasses,
		inputs: &mut BTreeMap<i32, TickInputs>,
	) -> Result<()> {
		for entry in entries {
			let (class_id, fields) = match &entry.command {
				Command::Create { class_id, fields, .. } => {
					if let Some(kind) = self.classify_class(*class_id) {
						self.live_kinds.insert(entry.index, kind);
						self.machines.insert(entry.index, WeaponStateMachine::default());
					}
					(*class_id, fields)
				}
				Command::Update { fields, .. } => (classes.get(entry.index).expect("update of live entity"), fields),
				Command::Delete => {
					self.live_kinds.remove(&entry.index);
					self.machines.remove(&entry.index);
					continue;
				}
				Command::Leave | Command::UpdateNoFields { .. } => continue,
			};

			if self.classify_class(class_id).is_none() {
				continue;
			}

			let source_named = self.source_named;
			let has_fire_seq = *self.has_fire_seq_change.entry(class_id).or_insert_with(|| {
				source_named
					.find_path(class_id, &["m_nFireSequenceStartTimeChange"])
					.is_some()
			});

			let tick_input = inputs.entry(entry.index).or_default();
			tick_input.attack_suppressed = has_fire_seq;

			for fv in fields {
				let field_kind = *self.field_cache.entry((class_id, fv.path)).or_insert_with(|| {
					let desc = source_named.describe_path(class_id, &fv.path);
					classify_weapon_field(desc.rsplit(['.', '/']).next().unwrap_or(""))
				});
				let Some(field_kind) = field_kind else { continue };

				let numeric = match field_ops::decode_value(self.source_schema, class_id, &fv.path, &fv.value)? {
					Value::U32(v) => f64::from(v),
					Value::I32(v) => f64::from(v),
					Value::F32(v) => f64::from(v),
					Value::Bool(v) => f64::from(u8::from(v)),
					Value::U64(v) => v as f64,
					other => bail!("unexpected weapon field value {other:?}"),
				};
				match field_kind {
					WeaponInputField::Owner => tick_input.owned = Some(numeric as u32 != INVALID_OWNER_HANDLE),
					WeaponInputField::LastShotTime => tick_input.shot = true,
					WeaponInputField::FireEvent => tick_input.fire_event = Some(numeric as u32),
					WeaponInputField::NextPrimaryAttack => tick_input.next_primary_attack = Some(numeric as u32),
					WeaponInputField::PinPulled => tick_input.pin_pulled = Some(numeric != 0.0),
					WeaponInputField::ThrowTime => tick_input.thrown = numeric != 0.0,
					WeaponInputField::InReload => tick_input.in_reload = Some(numeric != 0.0),
					WeaponInputField::Clip1 => tick_input.clip_changed = true,
					WeaponInputField::FireSequenceChange => tick_input.attack_suppressed = false,
					WeaponInputField::StartedArming => tick_input.arming = Some(numeric != 0.0),
				}
			}
		}
		Ok(())
	}

	pub(super) fn inject_states(
		&mut self,
		converted: &mut Vec<Entry>,
		restarted: &[i32],
		source_classes: &EntityClasses,
		mapper: &SchemaMapper<'_>,
	) -> Result<()> {
		let snapshot: Vec<(i32, Option<WeaponState>, u32)> = self
			.machines
			.iter()
			.map(|(&idx, m)| (idx, m.state, m.started_tick))
			.collect();

		for (entity_index, state_opt, started_tick) in snapshot {
			let was_restarted = restarted.contains(&entity_index);
			let pos = converted.binary_search_by_key(&entity_index, |e| e.index);
			let is_create = pos.is_ok_and(|i| matches!(converted[i].command, Command::Create { .. }));
			let Some(state) = state_opt else {
				continue;
			};
			if !was_restarted && !is_create {
				continue;
			}

			let target_class = match pos.ok().map(|i| &converted[i].command) {
				Some(Command::Create { class_id, .. }) => *class_id,
				_ => mapper.map_class(source_classes.get(entity_index).context("weapon missing class")?)?,
			};
			let Some(paths) = self.target_anim_paths(target_class) else {
				continue;
			};

			let state_code = state.as_u32();
			field_ops::merge_entity_fields(
				converted,
				entity_index,
				vec![
					FieldValue {
						path: paths.state,
						value: Bits::varint(u64::from(state_code)),
					},
					FieldValue {
						path: paths.timestamp,
						value: Bits::f32(started_tick as f32 * TICK_INTERVAL_SECS),
					},
				],
			);
		}
		Ok(())
	}
}
