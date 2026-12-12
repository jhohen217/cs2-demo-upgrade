use crate::assets;
use crate::codec::{self, Bits, Command, EntityClasses, FieldValue, Path, Schema};
use crate::convert::bench::{StageTimings, Timer};
use crate::convert::common::get_or_init_once;
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::pipeline::{Stage, StageAction, StreamFrame};
use crate::convert::resource;
use crate::convert::schema_map::NamedSchema;
use crate::convert::string_tables::{BaselineEvent, BaselineObserver};
use crate::demo::packet::{self, field, msg};
use crate::demo::{NetMessage, cmd, netmsg, pb};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

pub(crate) const SOURCE_LAST: i32 = 14129;
const TARGET_PATCH: u32 = 14130;

#[derive(Default, Debug)]
pub struct Report {
	pub frames: usize,
	pub models_replaced: u64,
	pub models_injected: u64,
}

fn phase2_to_plain_map() -> Result<&'static HashMap<u64, u64>> {
	static MAP: OnceLock<Result<HashMap<u64, u64>, String>> = OnceLock::new();
	get_or_init_once(&MAP, || {
		Ok(assets::phase2_weapons_14089()?
			.into_iter()
			.map(|stem| {
				(
					resource::resource_id(&format!("phase2/weapons/models/{stem}_ag2.vmdl")),
					resource::resource_id(&format!("weapons/models/{stem}.vmdl")),
				)
			})
			.collect())
	})
}

struct ModelFieldCache<'a> {
	named: &'a NamedSchema,
	// Dense cache indexed by `class_id`: `None` = uncomputed, `Some(path_opt)` = resolved `m_hModel` path.
	#[allow(clippy::option_option)]
	by_class: Vec<Option<Option<Path>>>,
}

impl<'a> ModelFieldCache<'a> {
	fn new(named: &'a NamedSchema, class_count: usize) -> Self {
		Self {
			named,
			by_class: vec![None; class_count],
		}
	}

	#[inline]
	fn model_path(&mut self, class_id: u32) -> Option<Path> {
		let idx = class_id as usize;
		if idx >= self.by_class.len() {
			self.by_class.resize(idx + 1, None);
		}
		if let Some(cached) = self.by_class[idx] {
			return cached;
		}
		let path = self.named.find_path(
			class_id,
			&["CBodyComponent", "m_skeletonInstance.m_modelState/m_hModel"],
		);
		self.by_class[idx] = Some(path);
		path
	}

	fn is_model(&mut self, class_id: u32, path: &Path) -> bool {
		self.model_path(class_id) == Some(*path)
	}
}

// Tracks classes whose active `instancebaseline` holds a `phase2` weapon model,
// storing the plain model `FieldValue` to inject on creates that omit `m_hModel`.
#[derive(Default)]
struct InheritedModels {
	observer: BaselineObserver,
	fields: BTreeMap<u32, FieldValue>,
}

impl InheritedModels {
	fn observe(
		&mut self,
		message: &NetMessage,
		schema: &Schema,
		models: &mut ModelFieldCache<'_>,
		phase2_to_plain: &HashMap<u64, u64>,
	) -> Result<()> {
		self.observer.observe_message(message, |event| match event {
			BaselineEvent::Cleared => {
				self.fields.clear();
				Ok(())
			}
			BaselineEvent::Entry { key, data } => {
				// Skip alternate baselines (`<class>:<alt>`); creates inherit the default `<class>` baseline.
				let Some(class_id) = std::str::from_utf8(key).ok().and_then(|s| s.parse::<u32>().ok()) else {
					return Ok(());
				};
				let (fields, _) = codec::decode_fields(schema, class_id, data)?;
				let plain = fields
					.iter()
					.find(|f| models.is_model(class_id, &f.path))
					.and_then(|f| {
						phase2_to_plain
							.get(&field_ops::read_resource_id(&f.value))
							.map(|&plain_id| FieldValue {
								path: f.path,
								value: Bits::varint(plain_id),
							})
					});
				match plain {
					Some(fv) => {
						self.fields.insert(class_id, fv);
					}
					None => {
						self.fields.remove(&class_id);
					}
				}
				Ok(())
			}
		})
	}
}

pub(crate) struct Port14130<'a> {
	schema: &'a Schema,
	models: ModelFieldCache<'a>,
	phase2_to_plain: &'static HashMap<u64, u64>,
	inherited: InheritedModels,
	live_classes: EntityClasses,
	headers_patched: usize,
	server_infos_patched: usize,
	report: Report,
}

impl<'a> Port14130<'a> {
	pub(crate) fn new(schema: &'a Schema, named: &'a NamedSchema) -> Result<Self> {
		Ok(Self {
			schema,
			models: ModelFieldCache::new(named, schema.classes.len()),
			phase2_to_plain: phase2_to_plain_map()?,
			inherited: InheritedModels::default(),
			live_classes: EntityClasses::default(),
			headers_patched: 0,
			server_infos_patched: 0,
			report: Report::default(),
		})
	}

	fn patch_file_header(&mut self, data: &[u8]) -> Result<Vec<u8>> {
		let (patched, replaced) = pb::set_varint(data, field::FILE_HEADER_PATCH_VERSION, u64::from(TARGET_PATCH))?;
		ensure!(replaced == 1, "DEM_FileHeader has {replaced} patch_version fields");
		self.headers_patched += 1;
		Ok(patched)
	}

	fn port_packet_frame(
		&mut self,
		frame: &mut StreamFrame<'_>,
		timings: &mut StageTimings,
	) -> Result<Option<Vec<u8>>> {
		let frame_cmd = frame.cmd();
		let is_full_packet = frame_cmd == cmd::FULL_PACKET;
		let t_dec = Timer::start();
		let mut carried = frame.entities.take();
		let cached = frame.stream.take();
		let data = frame.data()?;
		timings.add_decompress(t_dec);
		let t_split = Timer::start();
		let mut stream = StreamFrame::packet_stream(cached, frame_cmd, data)?;
		timings.add_packet_split(t_split);
		let carry = StreamFrame::can_carry(frame_cmd, &stream);
		let mut changed = false;

		for message in &mut stream.messages {
			if !is_full_packet {
				self.inherited
					.observe(message, self.schema, &mut self.models, self.phase2_to_plain)?;
			}
			match message.msg_type {
				msg::SVC_SERVER_INFO => {
					let (patched, replaced) =
						pb::set_varint(&message.payload, field::SERVER_INFO_PROTOCOL, u64::from(TARGET_PATCH))?;
					ensure!(replaced == 1, "svc_ServerInfo has {replaced} protocol fields");
					message.payload = patched.into();
					self.server_infos_patched += 1;
					changed = true;
				}
				msg::SVC_PACKET_ENTITIES => {
					if let Some(patched) =
						self.port_entity_message(message, is_full_packet, carry.then_some(&mut carried), timings)?
					{
						message.payload = patched.into();
						changed = true;
					}
				}
				_ => {}
			}
		}

		let result = if carried.is_some() {
			frame.stream = Some(stream);
			None
		} else if changed {
			let t_join = Timer::start();
			let out = packet::with_stream(frame_cmd, data, &netmsg::join(&stream))?;
			timings.add_packet_join(t_join);
			Some(out)
		} else {
			None
		};
		frame.entities = carried;
		Ok(result)
	}

	fn port_entity_message(
		&mut self,
		message: &NetMessage,
		is_full_packet: bool,
		mut carry: Option<&mut Option<codec::Decoded>>,
		timings: &mut StageTimings,
	) -> Result<Option<Vec<u8>>> {
		// Checkpoints decode against live entity classes without mutating them.
		let mut state = if is_full_packet {
			self.live_classes.clone()
		} else {
			std::mem::take(&mut self.live_classes)
		};
		let t_edec = Timer::start();
		let mut decoded = field_ops::take_or_decode_entities(
			carry.as_deref_mut().and_then(Option::take),
			self.schema,
			&mut state,
			&message.payload,
			&mut codec::DecodeScratch::default(),
		)?;
		timings.add_entity_decode(t_edec);

		let t_map = Timer::start();
		let mut touched = false;
		for entry in &mut decoded.entries {
			let (class_id, fields, is_create) = match &mut entry.command {
				Command::Create { class_id, fields, .. } => (*class_id, fields, true),
				Command::Update { fields, .. } => (
					state
						.get(entry.index)
						.with_context(|| format!("update of entity {}, which is not live", entry.index))?,
					fields,
					false,
				),
				_ => continue,
			};

			let Some(model_path) = self.models.model_path(class_id) else {
				continue;
			};
			let mut has_model = false;
			if let Ok(idx) = fields.binary_search_by(|f| f.path.as_slice().cmp(model_path.as_slice())) {
				has_model = true;
				let fv = &mut fields[idx];
				if let Some(&plain_id) = self.phase2_to_plain.get(&field_ops::read_resource_id(&fv.value)) {
					fv.value = Bits::varint(plain_id);
					touched = true;
					self.report.models_replaced += 1;
				}
			}
			if is_create
				&& !has_model
				&& let Some(plain) = self.inherited.fields.get(&class_id)
			{
				FieldEditor::new(fields).upsert(plain.path, plain.value.clone());
				touched = true;
				self.report.models_injected += 1;
			}
		}

		if !is_full_packet {
			self.live_classes = state;
		}
		timings.add_schema_map(t_map);
		if let Some(slot) = carry
			&& pb::get_bytes(&message.payload, codec::entity::TAG_NON_TRANSMITTED_ENTITIES)?.is_some()
		{
			*slot = Some(decoded);
			return Ok(None);
		}
		if !touched {
			return Ok(None);
		}

		let t_eenc = Timer::start();
		let (encoded, field_bits) = codec::encode_message_entities(
			self.schema,
			&message.payload,
			&decoded.entries,
			false,
			decoded.padding(),
			&decoded.tail,
		)?;
		let serialized = codec::serialized_entities(&decoded.entries, &field_bits);
		let mut edits = [
			pb::Edit::bytes(field::PACKET_ENTITIES_ENTITY_DATA, &encoded),
			pb::Edit::bytes(field::PACKET_ENTITIES_SERIALIZED_ENTITIES, &serialized),
		];
		let patched = pb::set_fields(&message.payload, &mut edits)?;
		ensure!(
			edits[0].replaced == 1,
			"svc_PacketEntities has {} entity_data fields",
			edits[0].replaced
		);
		ensure!(
			edits[1].replaced == 1,
			"svc_PacketEntities has {} serialized_entities fields",
			edits[1].replaced
		);
		timings.add_entity_encode(t_eenc);
		Ok(Some(patched))
	}

	pub(crate) fn finish(self) -> Result<Report> {
		ensure!(
			self.headers_patched == 1,
			"expected one DEM_FileHeader, patched {}",
			self.headers_patched
		);
		ensure!(self.server_infos_patched >= 1, "no svc_ServerInfo found to patch");
		Ok(self.report)
	}
}

impl Stage for Port14130<'_> {
	fn process(&mut self, frame: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<StageAction> {
		self.report.frames += 1;
		let frame_cmd = frame.cmd();
		if frame_cmd == cmd::FILE_HEADER {
			Ok(StageAction::Replace(self.patch_file_header(frame.data()?)?))
		} else if packet::carries_messages(frame_cmd) {
			match self.port_packet_frame(frame, timings)? {
				Some(bytes) => Ok(StageAction::Replace(bytes)),
				None => Ok(StageAction::Pass),
			}
		} else {
			Ok(StageAction::Pass)
		}
	}
}
