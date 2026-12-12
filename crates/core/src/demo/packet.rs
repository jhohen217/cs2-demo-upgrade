use crate::demo::{Frame, Stream, cmd, netmsg, pb};
use anyhow::{Context, Result};

pub mod msg {
	// NET_Messages / SVC_Messages:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
	pub const NET_TICK: u32 = 4;
	pub const NET_SPAWN_GROUP_LOAD: u32 = 8;
	pub const NET_SPAWN_GROUP_MANIFEST_UPDATE: u32 = 9;
	pub const SVC_SERVER_INFO: u32 = 40;
	pub const SVC_CREATE_STRING_TABLE: u32 = 44;
	pub const SVC_UPDATE_STRING_TABLE: u32 = 45;
	pub const SVC_CLEAR_ALL_STRING_TABLES: u32 = 51;
	pub const SVC_PACKET_ENTITIES: u32 = 55;
	pub const UM_PARTICLE_MANAGER: u32 = 145;
	pub const GE_SOURCE1_LEGACY_GAME_EVENT_LIST: u32 = 205;
	pub const GE_SOURCE1_LEGACY_GAME_EVENT: u32 = 207;
	pub const CS_UM_WEAPON_MAG_DROP: u32 = 389;
}

pub mod field {
	// CDemoFileHeader, CDemoFileInfo, CDemoPacket, CDemoFullPacket:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/demo.proto
	pub const FILE_HEADER_PATCH_VERSION: u32 = 2;
	pub const FILE_HEADER_SERVER_NAME: u32 = 3;
	pub const FILE_HEADER_MAP_NAME: u32 = 5;
	pub const FILE_HEADER_BUILD_NUM: u32 = 13;
	pub const FILE_HEADER_SERVER_START_TICK: u32 = 15;
	pub const FILE_INFO_PLAYBACK_TIME: u32 = 1;
	pub const FILE_INFO_PLAYBACK_TICKS: u32 = 2;
	pub const FILE_INFO_PLAYBACK_FRAMES: u32 = 3;
	pub const SPAWN_GROUPS_MSGS: u32 = 3;
	pub const PACKET_DATA: u32 = 3;
	pub const FULL_PACKET_STRING_TABLE: u32 = 1;
	pub const FULL_PACKET_PACKET: u32 = 2;

	// CNETMsg_Tick / CNETMsg_SpawnGroup_Load / CSVCMsg_ServerInfo / CSVCMsg_PacketEntities:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
	pub const NET_TICK_TICK: u32 = 1;
	pub const SPAWN_GROUP_LOAD_MANIFEST: u32 = 8;
	pub const SPAWN_GROUP_MANIFEST_UPDATE_MANIFEST: u32 = 2;
	pub const SERVER_INFO_PROTOCOL: u32 = 1;
	pub const SERVER_INFO_MAX_CLASSES: u32 = 11;
	pub const SERVER_INFO_GAME_SESSION_MANIFEST: u32 = 20;
	pub const PACKET_ENTITIES_UPDATED_ENTRIES: u32 = 2;
	pub const PACKET_ENTITIES_ENTITY_DATA: u32 = 7;
	pub const PACKET_ENTITIES_SERIALIZED_ENTITIES: u32 = 13;
	pub const PACKET_ENTITIES_HAS_PVS_VIS_BITS: u32 = 16;
}

pub fn carries_messages(frame_cmd: u32) -> bool {
	matches!(frame_cmd, cmd::PACKET | cmd::SIGNON_PACKET | cmd::FULL_PACKET)
}

pub fn stream(frame_cmd: u32, data: &[u8]) -> Result<&[u8]> {
	let packet = if frame_cmd == cmd::FULL_PACKET {
		match pb::get_bytes(data, field::FULL_PACKET_PACKET)? {
			Some(inner) => inner,
			None => return Ok(&[]),
		}
	} else {
		data
	};
	Ok(pb::get_bytes(packet, field::PACKET_DATA)?.unwrap_or_default())
}

pub fn messages(frame: &Frame<'_>) -> Result<Stream> {
	let data = frame.data()?;
	netmsg::split(stream(frame.cmd, &data)?).with_context(|| frame.describe())
}

fn set_packet_data(packet: &[u8], stream: &[u8]) -> Result<Vec<u8>> {
	let (mut out, replaced) = pb::set_bytes(packet, field::PACKET_DATA, stream)?;
	if replaced == 0 {
		pb::write_bytes_field(&mut out, field::PACKET_DATA, stream);
	}
	Ok(out)
}

pub fn with_stream(frame_cmd: u32, data: &[u8], stream: &[u8]) -> Result<Vec<u8>> {
	if frame_cmd == cmd::FULL_PACKET {
		let inner = pb::get_bytes(data, field::FULL_PACKET_PACKET)?.context("full packet without packet")?;
		let inner = set_packet_data(inner, stream)?;
		Ok(pb::set_bytes(data, field::FULL_PACKET_PACKET, &inner)?.0)
	} else {
		set_packet_data(data, stream)
	}
}
