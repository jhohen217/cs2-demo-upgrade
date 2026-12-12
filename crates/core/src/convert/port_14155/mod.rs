#[cfg(feature = "pack-assets")]
mod ag2_compile;
#[cfg(feature = "pack-assets")]
mod ag2_eval;
#[cfg(feature = "pack-assets")]
mod ag2_expr;
#[cfg(feature = "pack-assets")]
mod ag2_symbols;
#[cfg(feature = "pack-assets")]
mod check;
#[cfg(feature = "pack-assets")]
mod effects;
#[cfg(feature = "pack-assets")]
mod inputs;
#[cfg(feature = "pack-assets")]
mod pawn;
#[cfg(feature = "pack-assets")]
mod port;
#[cfg(feature = "pack-assets")]
mod recipe;
#[cfg(feature = "pack-assets")]
mod tracker;
#[cfg(feature = "pack-assets")]
mod weapons;
#[cfg(all(feature = "pack-assets", not(target_arch = "wasm32")))]
mod window;

use crate::convert::schema_map::{PAWN_CLASS_NAME, SchemaRules};

#[cfg(feature = "pack-assets")]
pub use check::{check_layout, check_output, check_stream};
#[cfg(feature = "pack-assets")]
pub use port::Report;
#[cfg(feature = "pack-assets")]
pub(crate) use port::{Port14155, TargetBundle};
#[cfg(all(feature = "pack-assets", not(target_arch = "wasm32")))]
pub(crate) use window::{Windowed14155, WriterItem, WriterTimings, run_writer_batch};

#[cfg(feature = "pack-assets")]
pub(super) const FL_ONGROUND: u32 = 1;

#[cfg(feature = "pack-assets")]
pub(super) fn is_weapon_class(
	schema: &crate::codec::Schema,
	named: &crate::convert::schema_map::NamedSchema,
	class_id: u32,
) -> bool {
	schema.class_name(class_id) != PAWN_CLASS_NAME
		&& named
			.find_path(
				class_id,
				&[
					"CBodyComponent",
					"m_animationController/m_nSecondarySkeletonMasterCount",
				],
			)
			.is_some()
		&& named.find_path(class_id, &["m_iClip1"]).is_some()
}

pub const SOURCE_FIRST: i32 = 14130;
pub const SOURCE_LAST: i32 = 14141;
pub const TARGET_PATCH: u32 = 14155;

/// Schema changes from 14141 to 14155; also used by extract-ref to derive baseline defaults.
pub const SCHEMA_RULES: SchemaRules = SchemaRules {
	renames: &[
		("CEntityIdentity", "m_nameStringableIndex", "m_nameStringTableIndex"),
		("CLightComponent", "m_nIndirectLight", "m_nBounceLight"),
	],
	moves: &[
		(
			PAWN_CLASS_NAME,
			"m_aimPunchTickBase",
			&["m_pAimPunchServices", "m_predictableBaseTick"],
		),
		(
			PAWN_CLASS_NAME,
			"m_aimPunchTickFraction",
			&["m_pAimPunchServices", "m_predictableBaseTickInterpAmount"],
		),
		(
			PAWN_CLASS_NAME,
			"m_aimPunchAngle",
			&["m_pAimPunchServices", "m_predictableBaseAngle"],
		),
		(
			PAWN_CLASS_NAME,
			"m_aimPunchAngleVel",
			&["m_pAimPunchServices", "m_predictableBaseAngleVel"],
		),
	],
	top_level_copies: &[],
};
