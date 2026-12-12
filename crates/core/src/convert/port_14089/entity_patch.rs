use crate::codec::{Bits, Command, EntityClasses, Entry, FieldValue, Path, Schema, Value};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::port_14089::weapon_anim::WeaponState;
use crate::convert::schema_map::{FastMap, NamedSchema, PAWN_CLASS_NAME};
use crate::demo::{NetMessage, pb};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;

const GAMERULES_PROXY_CLASS_NAME: &str = "CCSGameRulesProxy";

const MODEL_STATE_PREFIX: &str = "m_skeletonInstance.m_modelState";
const BERETTA_BODY_MESHES: u64 = 3;
const BERETTA_HOLSTER_MESH: u64 = 8;

// `GE_FireBullets` (452) field 10 (`sound_type`): pre-14002 silenced shots used 10 instead of 9.
const GE_FIRE_BULLETS: u32 = 452;
const FIRE_BULLETS_SOUND_TYPE_TAG: u32 = 10;
const OLD_SILENCED_SOUND_TYPE: u64 = 10;
const NEW_SILENCED_SOUND_TYPE: u64 = 9;

pub(super) fn patch_silenced_shot(message: &NetMessage) -> Result<Option<Vec<u8>>> {
	if message.msg_type == GE_FIRE_BULLETS
		&& pb::get_varint(&message.payload, FIRE_BULLETS_SOUND_TYPE_TAG)? == Some(OLD_SILENCED_SOUND_TYPE)
	{
		return Ok(Some(
			pb::set_varint(&message.payload, FIRE_BULLETS_SOUND_TYPE_TAG, NEW_SILENCED_SOUND_TYPE)?.0,
		));
	}
	Ok(None)
}

#[derive(Clone, Copy, Default)]
struct ClassFixupPaths {
	weapon_mesh: Option<(Path, Path)>,
	weapon_anim_state: Option<Path>,
	controller_pair: Option<(Path, Path)>,
	ragdoll_pair: Option<(Path, Path)>,
}

// Applies small 14089-native field invariants: weapon body-group choices (incl. Dual Berettas),
// weapon baseline HOLSTERED default, pawn `m_hDefaultController`, and pre-14069 `m_bRagdollClientSide`.
pub(super) struct NativeExtras<'a> {
	target_named: &'a NamedSchema,
	copy_ragdoll_on_entities: bool,
	cache: BTreeMap<u32, ClassFixupPaths>,
}

impl<'a> NativeExtras<'a> {
	pub(super) fn new(source_named: &NamedSchema, target_named: &'a NamedSchema) -> Result<Self> {
		let source_pawn = source_named
			.class_id(PAWN_CLASS_NAME)
			.context("source schema lacks CCSPlayerPawn")?;
		// Only synthesize `m_bRagdollClientSide` when the source schema lacks it (pre-14069).
		let copy_ragdoll_on_entities = source_named.find_path(source_pawn, &["m_bRagdollClientSide"]).is_none();
		Ok(Self {
			target_named,
			copy_ragdoll_on_entities,
			cache: BTreeMap::new(),
		})
	}

	fn paths_for(&mut self, target_class: u32) -> ClassFixupPaths {
		let target_named = self.target_named;
		*self.cache.entry(target_class).or_insert_with(|| {
			let mask_key = format!("{MODEL_STATE_PREFIX}/m_MeshGroupMask");
			let choices_key = format!("{MODEL_STATE_PREFIX}/m_nBodyGroupChoices");
			let weapon_anim_state = target_named.find_path(target_class, &["m_iWeaponGameplayAnimState"]);
			let weapon_mesh = weapon_anim_state.and_then(|_| {
				Some((
					target_named.find_path(target_class, &["CBodyComponent", &mask_key])?,
					target_named.find_path(target_class, &["CBodyComponent", &choices_key])?,
				))
			});
			let controller_pair = target_named
				.find_path(target_class, &["m_hController"])
				.zip(target_named.find_path(target_class, &["m_hDefaultController"]));
			let ragdoll_pair = target_named
				.find_path(target_class, &["m_bClientSideRagdoll"])
				.zip(target_named.find_path(target_class, &["m_bRagdollClientSide"]));
			ClassFixupPaths {
				weapon_mesh,
				weapon_anim_state,
				controller_pair,
				ragdoll_pair,
			}
		})
	}

	pub(super) fn apply_to_entity(&mut self, target_class: u32, fields: &mut Vec<FieldValue>) {
		let paths = self.paths_for(target_class);
		self.apply_common(paths, fields, self.copy_ragdoll_on_entities);
	}

	pub(super) fn apply_to_baseline(&mut self, target_class: u32, fields: &mut Vec<FieldValue>) {
		let paths = self.paths_for(target_class);
		self.apply_common(paths, fields, false);
		// Native 14089 weapon baselines hold a non-zero state; state 0 draws never-equipped weapons in hand.
		if let Some(state_path) = paths.weapon_anim_state {
			FieldEditor::new(fields).upsert(state_path, Bits::varint(u64::from(WeaponState::Holstered.as_u32())));
		}
	}

	fn apply_common(&self, paths: ClassFixupPaths, fields: &mut Vec<FieldValue>, copy_ragdoll: bool) {
		let mut editor = FieldEditor::new(fields);
		if let Some((mask_path, choices_path)) = paths.weapon_mesh
			&& let Some(mask_bits) = editor.find(&mask_path)
		{
			let mask = field_ops::read_resource_id(mask_bits);
			if mask.count_ones() == 2
				&& (mask & BERETTA_HOLSTER_MESH) != 0
				&& (mask & BERETTA_BODY_MESHES).count_ones() == 1
			{
				editor.set_body_group_choices(&choices_path, &[(mask & BERETTA_BODY_MESHES).trailing_zeros(), 0]);
			} else {
				let choice = if mask.count_ones() == 1 {
					mask.trailing_zeros()
				} else {
					0
				};
				editor.set_body_group_choices(&choices_path, &[choice]);
			}
		}
		if let Some((from, to)) = paths.controller_pair {
			editor.copy_if_present(&from, to);
		}
		if copy_ragdoll && let Some((from, to)) = paths.ragdoll_pair {
			editor.copy_if_present(&from, to);
		}
	}
}

#[derive(Clone, Copy)]
struct RoundLifecyclePaths {
	class_id: u32,
	has_match_started: Path,
	total_rounds_played: Path,
	round_win_status: Path,
	round_win_reason: Path,
	round_end_winner_team: Path,
	round_end_reason: Path,
	round_end_count: Path,
	round_start_round_number: Path,
	round_start_count: Path,
}

pub(super) struct RoundLifecycleTracker<'a> {
	target_schema: &'a Schema,
	paths: Option<RoundLifecyclePaths>,
	has_match_started: bool,
	total_rounds_played: i32,
	round_win_status: i32,
	round_win_reason: i32,
	round_end_winner_team: i32,
	round_end_reason: i32,
	round_end_count: u8,
	round_start_round_number: i32,
	round_start_count: u8,
}

impl<'a> RoundLifecycleTracker<'a> {
	pub(super) fn new(
		source_named: &NamedSchema,
		target_schema: &'a Schema,
		target_named: &NamedSchema,
	) -> Result<Self> {
		let needs_synthesis = source_named.class_id(GAMERULES_PROXY_CLASS_NAME).is_some_and(|src_gr| {
			source_named
				.find_path(src_gr, &["m_pGameRules", "m_nRoundStartCount"])
				.is_none()
				&& source_named
					.find_path(src_gr, &["m_pGameRules", "m_nRoundEndCount"])
					.is_none()
		});

		let paths = if needs_synthesis {
			let class_id = target_named
				.class_id(GAMERULES_PROXY_CLASS_NAME)
				.context("14089 target schema lacks CCSGameRulesProxy")?;
			let req = |field: &str| {
				target_named
					.find_path(class_id, &["m_pGameRules", field])
					.with_context(|| {
						format!("14089 target schema lacks {GAMERULES_PROXY_CLASS_NAME}.m_pGameRules.{field}")
					})
			};
			Some(RoundLifecyclePaths {
				class_id,
				has_match_started: req("m_bHasMatchStarted")?,
				total_rounds_played: req("m_totalRoundsPlayed")?,
				round_win_status: req("m_iRoundWinStatus")?,
				round_win_reason: req("m_eRoundWinReason")?,
				round_end_winner_team: req("m_iRoundEndWinnerTeam")?,
				round_end_reason: req("m_eRoundEndReason")?,
				round_end_count: req("m_nRoundEndCount")?,
				round_start_round_number: req("m_iRoundStartRoundNumber")?,
				round_start_count: req("m_nRoundStartCount")?,
			})
		} else {
			None
		};

		Ok(Self {
			target_schema,
			paths,
			has_match_started: false,
			total_rounds_played: 0,
			round_win_status: 0,
			round_win_reason: 0,
			round_end_winner_team: 0,
			round_end_reason: 0,
			round_end_count: 0,
			round_start_round_number: 0,
			round_start_count: 0,
		})
	}

	fn decode_bool(&self, class_id: u32, path: &Path, bits: &Bits) -> Result<bool> {
		match field_ops::decode_value(self.target_schema, class_id, path, bits)? {
			Value::Bool(v) => Ok(v),
			other => bail!("expected bool for {GAMERULES_PROXY_CLASS_NAME} {path:?}, got {other:?}"),
		}
	}

	fn decode_i32(&self, class_id: u32, path: &Path, bits: &Bits) -> Result<i32> {
		match field_ops::decode_value(self.target_schema, class_id, path, bits)? {
			Value::I32(v) => Ok(v),
			other => bail!("expected i32 for {GAMERULES_PROXY_CLASS_NAME} {path:?}, got {other:?}"),
		}
	}

	pub(super) fn apply_to_entity(
		&mut self,
		target_class: u32,
		fields: &mut Vec<FieldValue>,
		is_create: bool,
		is_full_packet: bool,
	) -> Result<()> {
		let Some(p) = self.paths else {
			return Ok(());
		};
		if target_class != p.class_id {
			return Ok(());
		}

		let mut editor = FieldEditor::new(fields);
		if is_full_packet {
			if self.round_start_count > 0 {
				editor.upsert(p.round_start_count, Bits::varint(u64::from(self.round_start_count)));
				editor.upsert(p.round_start_round_number, Bits::zigzag(self.round_start_round_number));
			} else if let Some(b) = editor.find(&p.has_match_started)
				&& self.decode_bool(p.class_id, &p.has_match_started, b)?
			{
				let rounds = match editor.find(&p.total_rounds_played) {
					Some(rb) => self.decode_i32(p.class_id, &p.total_rounds_played, rb)?,
					None => 0,
				};
				editor.upsert(p.round_start_count, Bits::varint(1));
				editor.upsert(p.round_start_round_number, Bits::zigzag(rounds));
			}
			if self.round_end_count > 0 {
				editor.upsert(p.round_end_count, Bits::varint(u64::from(self.round_end_count)));
				editor.upsert(p.round_end_reason, Bits::zigzag(self.round_end_reason));
				editor.upsert(p.round_end_winner_team, Bits::zigzag(self.round_end_winner_team));
			}
			return Ok(());
		}

		let prev_live = self.has_match_started;
		let prev_win_reason = self.round_win_reason;
		if is_create {
			self.has_match_started = false;
			self.total_rounds_played = 0;
			self.round_win_status = 0;
			self.round_win_reason = 0;
		}
		if let Some(b) = editor.find(&p.has_match_started) {
			self.has_match_started = self.decode_bool(p.class_id, &p.has_match_started, b)?;
		}
		if let Some(b) = editor.find(&p.total_rounds_played) {
			self.total_rounds_played = self.decode_i32(p.class_id, &p.total_rounds_played, b)?;
		}
		if let Some(b) = editor.find(&p.round_win_status) {
			self.round_win_status = self.decode_i32(p.class_id, &p.round_win_status, b)?;
		}
		if let Some(b) = editor.find(&p.round_win_reason) {
			self.round_win_reason = self.decode_i32(p.class_id, &p.round_win_reason, b)?;
		}

		// Check `prev_live` because `m_bHasMatchStarted` flips false on the final round's end tick.
		if prev_win_reason == 0 && self.round_win_reason != 0 && (prev_live || self.has_match_started) {
			self.round_end_count = self.round_end_count.wrapping_add(1);
			self.round_end_reason = self.round_win_reason;
			self.round_end_winner_team = self.round_win_status;
			editor.upsert(p.round_end_count, Bits::varint(u64::from(self.round_end_count)));
			editor.upsert(p.round_end_reason, Bits::zigzag(self.round_end_reason));
			editor.upsert(p.round_end_winner_team, Bits::zigzag(self.round_end_winner_team));
		}

		if (!prev_live && self.has_match_started)
			|| (prev_win_reason != 0 && self.round_win_reason == 0 && self.has_match_started)
		{
			self.round_start_count = self.round_start_count.wrapping_add(1);
			self.round_start_round_number = self.total_rounds_played;
			editor.upsert(p.round_start_count, Bits::varint(u64::from(self.round_start_count)));
			editor.upsert(p.round_start_round_number, Bits::zigzag(self.round_start_round_number));
		}

		Ok(())
	}
}

// Verifies ported entity entries contain no removed classes and no unmapped plain weapon models.
pub(super) struct OutputVerifier<'a> {
	target_schema: &'a Schema,
	target_named: &'a NamedSchema,
	removed_class_names: &'static [&'static str],
	plain_weapon_models: BTreeMap<u64, u64>,
	is_model_field: FastMap<(u32, Path), bool>,
}

impl<'a> OutputVerifier<'a> {
	pub(super) fn new(
		target_schema: &'a Schema,
		target_named: &'a NamedSchema,
		removed_class_names: &'static [&'static str],
		plain_weapon_models: BTreeMap<u64, u64>,
	) -> Self {
		Self {
			target_schema,
			target_named,
			removed_class_names,
			plain_weapon_models,
			is_model_field: FastMap::default(),
		}
	}

	pub(super) fn verify_entries(&mut self, entries: &[Entry], live_classes: &EntityClasses) -> Result<()> {
		for entry in entries {
			let (class_id, fields) = match &entry.command {
				Command::Create { class_id, fields, .. } => (*class_id, fields),
				Command::Update { fields, .. } => (
					live_classes
						.get(entry.index)
						.with_context(|| format!("update of entity {} which is not live", entry.index))?,
					fields,
				),
				_ => continue,
			};
			let class_name = self.target_schema.class_name(class_id);
			ensure!(
				!self.removed_class_names.contains(&class_name),
				"output still contains removed class {class_name}"
			);
			let target_named = self.target_named;
			for fv in fields {
				let is_model = *self.is_model_field.entry((class_id, fv.path)).or_insert_with(|| {
					target_named
						.describe_path(class_id, &fv.path)
						.ends_with("m_modelState/m_hModel")
				});
				if is_model {
					ensure!(
						!self
							.plain_weapon_models
							.contains_key(&field_ops::read_resource_id(&fv.value)),
						"{} still references a plain weapon model",
						target_named.describe_path(class_id, &fv.path)
					);
				}
			}
		}
		Ok(())
	}
}
