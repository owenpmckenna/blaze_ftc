use std::cmp::PartialEq;
use std::error::Error;
use std::panic::UnwindSafe;
use crate::control::hardware::LynxHub;
use crate::serialization::i2c_comms::i2c_device::I2CDevice;
use crate::serialization::i2c_comms::octoquad_i2c::OctoQuadRegisters::*;
use crate::serialization::i2c_comms::octoquad_i2c::RegisterType::{Int16, Int32, UInt16, UInt8};
use crate::serialization::i2c_comms::pinpoint_i2c::{PinpointI2C, PinpointSnapshot};
use crate::serialization::lynx_commands::base_lynx_command::LynxCommand;
use crate::serialization::lynx_commands::lynx_commands::LynxI2CWriteReadMultipleBytesCommandData;
use crossbeam_channel::{unbounded, Receiver, Sender};
use num_enum::{IntoPrimitive, TryFromPrimitive};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use bitflags::{bitflags, Flags};
use bytemuck::bytes_of;
use strum_macros::EnumIter;

pub struct OctoQuadI2C {
	hub: &'static LynxHub,
	bus: u8,
	i2c_addr: u8,
	packets_in_flight: Arc<Mutex<Vec<u8>>>,
	pub mistake_alert_sender: Option<Sender<Instant>>,
	read_mode: ReadMode,
	wait_set_pos: (Sender<(f32, f32, f32)>, Receiver<(f32, f32, f32)>)
}
impl I2CDevice<OctoQuadSnapshot, OctoQuadRegisters> for OctoQuadI2C {
	fn get_location(&self) -> (&'static LynxHub, u8, u8) {
		(self.hub, self.bus, self.i2c_addr)
	}

	fn get_read_mode(&self) -> u8 {
		self.read_mode.bits()
	}

	fn get_packet_utils(&self) -> (&Arc<Mutex<Vec<u8>>>, &Option<Sender<Instant>>) {
		(&self.packets_in_flight, &self.mistake_alert_sender)
	}

	fn send_bulk_read(&self) {
		if let Ok((x, y, rad)) = self.wait_set_pos.1.try_recv() {
			self.write_position(x, y, rad);
		}
		self.fire_bulk_read_request();
	}

	fn send_device_message(&mut self, msg: String) {
		//x,y,orientation
		let mut split = msg.split(",").into_iter();
		let x: f32 = split.next().unwrap().parse().unwrap();
		let y: f32 = split.next().unwrap().parse().unwrap();
		let rad: f32 = split.next().unwrap().parse().unwrap();
		self.wait_set_pos.0.send((x, y, rad)).unwrap();
	}
}
impl OctoQuadI2C {
	pub fn new(hub: &'static LynxHub, bus: u8, i2c_addr: u8, read_mode: ReadMode) -> Self {
		Self {
			hub,
			bus,
			i2c_addr,
			packets_in_flight: Arc::new(Mutex::new(vec![])),
			mistake_alert_sender: None,
			read_mode,
			wait_set_pos: unbounded()
		}
	}
	pub fn fire_bulk_read_request(&self) {
		log::trace!("firing octoquad bulk read req");
		let (start, end) = OctoQuadRegisters::get_from_readmode(self.read_mode);
		let cmd = self.get_read_cmd_for_registers(start, end);
		let pif = self.hub.send_lynx_packet(cmd);
		self.add_pif(pif);
	}
	pub fn fire_bulk_read_req_func(&self) -> Box<dyn FnMut() + 'static + Send + Sync + UnwindSafe> {
		let quad = OctoQuadI2C {
			hub: self.hub,
			bus: self.bus,
			i2c_addr: self.i2c_addr,
			packets_in_flight: self.packets_in_flight.clone(),
			mistake_alert_sender: None,
			read_mode: self.read_mode,
			wait_set_pos: self.wait_set_pos.clone()
		};
		Box::new(move || {
			quad.fire_bulk_read_request();
		})
	}
	pub const fn get_read_cmd_for_registers(&self, start: OctoQuadRegisters, end: OctoQuadRegisters) -> LynxCommand {
		let start_addr = start.addr();
		let addr_end = end.addr() + end.get_len();
		let bytes = addr_end - start_addr;
		self.get_read_lynx_command(start_addr, bytes)
	}
	pub const fn get_read_lynx_command(&self, i2c_start_addr: u8, bytes_to_read: u8) -> LynxCommand {
		LynxCommand::LynxI2CWriteReadMultipleBytesCommand(LynxI2CWriteReadMultipleBytesCommandData {
			i2c_bus: self.bus,
			i2c_addr_7bit: self.i2c_addr,
			bytes_to_read,
			i2c_start_addr
		})
	}
	fn write_position(&self, x: f32, y: f32, rad: f32) {
		const IN_TO_MM: f32 = 25.4;
		self.write_register(LOCALIZER_X, (x * IN_TO_MM) as i16);
		self.write_register(LOCALIZER_Y, (y * IN_TO_MM) as i16);
		self.write_register(LOCALIZER_H, (x * 5000.0) as i16);
	}
	/*    public void setLocalizerPose(int posX_mm, int posY_mm, float heading_rad)
    {
        verifyInitialization();

        ByteBuffer buf = ByteBuffer.allocate(6);
        buf.order(OCTOQUAD_ENDIAN);

        buf.putShort((short)posX_mm);
        buf.putShort((short)posY_mm);
        buf.putShort((short) (heading_rad / SCALAR_LOCALIZER_HEADING));

        writeContiguousRegisters(Register.LOCALIZER_X, Register.LOCALIZER_H, buf.array());
    }
*/

}


enum RegisterType {
	UInt8,
	Int32,
	Int16,
	UInt16,
	Float32
}
impl RegisterType {
	fn get_len(&self) -> u8 {
		match self {
			UInt8 => {1}
			Int32 => {4}
			Int16 => {2}
			UInt16 => {2}
			RegisterType::Float32 => {4}
		}
	}
}
#[derive(Copy, Clone, Debug)]
pub struct OctoQuadSnapshot {
	pub localizer: Option<OctoQuadLocalizerData>,
	pub positions: Option<EncoderPosSnapshot>,
	pub velocities: Option<EncoderVelSnapshot>,
	pub enc_crc: Option<u16>
}
impl TryFrom<(u8, Vec<u8>)> for OctoQuadSnapshot {
	fn try_from((rm, value): (u8, Vec<u8>)) -> Result<Self, Self::Error> {
		let mut data = value.as_slice();
		let rm = ReadMode::from_bits_truncate(rm);
		let ld = if rm.contains(ReadMode::LOCALIZER) {
			let ld = OctoQuadLocalizerData::from(data);
			data = &data.get(15..).ok_or("bad data 0")?;
			Some(ld.expect("octoquad decode failed"))
		} else {None};
		let pos: Option<EncoderPosSnapshot> = if rm.contains(ReadMode::POSITIONS) {
			let ld: EncoderPosSnapshot = bytemuck::pod_read_unaligned(&data[0..32]);
			data = &data.get(32..).ok_or("bad data 1")?;
			Some(ld)
		} else {None};
		let vel: Option<EncoderVelSnapshot> = if rm.contains(ReadMode::VELOCITY) {
			let ld: EncoderVelSnapshot = bytemuck::pod_read_unaligned(&data[0..16]);
			data = &data.get(16..).ok_or("bad data 2")?;
			Some(ld)
		} else {None};
		let crc = if data.len() == 2 {
			Some(u16::from_le_bytes(data.get(0..2).ok_or("bad data 3")?.try_into().unwrap()))
		} else {None};
		Ok(Self {localizer: ld, positions: pos, velocities: vel, enc_crc: crc})
	}

	type Error = &'static str;
}
impl Into<Vec<u8>> for OctoQuadSnapshot {
	fn into(self) -> Vec<u8> {
		let mut total = vec![];
		if let Some(it) = &self.localizer {
			total.extend_from_slice(&it.into());
		}
		if let Some(it) = &self.positions {
			total.extend_from_slice(&bytes_of(it));
		}
		if let Some(it) = &self.velocities {
			total.extend_from_slice(&bytes_of(it));
		}
		if let Some(it) = &self.enc_crc {
			total.extend_from_slice(&it.to_le_bytes());
		}
		total
	}
}
#[derive(Clone, Copy, Debug)]
pub struct OctoQuadLocalizerData {
	pub localizer_status: LocalizerStatus,
	pub vel_x_mm_s: i16,
	pub vel_y_mm_s: i16,
	pub vel_heading_rad_s: f32,
	pub pos_x_mm: i16,
	pub pos_y_mm: i16,
	pub heading_rad: f32,
	pub crc: u16,
}
impl OctoQuadLocalizerData {
	fn from(value: &[u8]) -> Result<Self, Box<dyn Error>> {
		const SCALAR_LOCALIZER_HEADING_VELOCITY: f32 = 1.0/600.0;
		const SCALAR_LOCALIZER_HEADING: f32 = 1.0/5000.0;
		let localizer_status = value[0].try_into()?;
		let vel_x_mm_s = i16::from_le_bytes(value[1..3].try_into()?);
		let vel_y_mm_s = i16::from_le_bytes(value[3..5].try_into()?);
		let vel_heading_rad_s = i16::from_le_bytes(value[5..7].try_into()?) as f32 * SCALAR_LOCALIZER_HEADING_VELOCITY;
		let pos_x_mm = i16::from_le_bytes(value[7..9].try_into()?);
		let pos_y_mm = i16::from_le_bytes(value[9..11].try_into()?);
		let heading_rad = i16::from_le_bytes(value[11..13].try_into()?) as f32 * SCALAR_LOCALIZER_HEADING;
		let crc = u16::from_le_bytes(value[13..15].try_into()?);
		Ok(Self {localizer_status, vel_x_mm_s, vel_y_mm_s, vel_heading_rad_s, pos_x_mm, pos_y_mm, heading_rad, crc})
	}
	fn into(&self) -> Vec<u8> {
		const SCALAR_LOCALIZER_HEADING_VELOCITY: f32 = 1.0/600.0;
		const SCALAR_LOCALIZER_HEADING: f32 = 1.0/5000.0;
		let mut start = vec![];
		start.extend_from_slice(&[self.localizer_status as u8]);
		start.extend_from_slice(&self.vel_x_mm_s.to_le_bytes());
		start.extend_from_slice(&self.vel_y_mm_s.to_le_bytes());
		start.extend_from_slice(&((self.vel_heading_rad_s / SCALAR_LOCALIZER_HEADING_VELOCITY) as i16).to_le_bytes());
		start.extend_from_slice(&self.pos_x_mm.to_le_bytes());
		start.extend_from_slice(&self.pos_y_mm.to_le_bytes());
		start.extend_from_slice(&((self.heading_rad / SCALAR_LOCALIZER_HEADING) as i16).to_le_bytes());
		start.extend_from_slice(&self.crc.to_le_bytes());
		start
	}
}
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable, Debug)]
#[repr(C)]
pub struct EncoderPosSnapshot {
	pub pos: [i32; 8]
}
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable, Debug)]
#[repr(C)]
pub struct EncoderVelSnapshot {
	pub vel: [i16; 8]
}
#[repr(u8)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, TryFromPrimitive, IntoPrimitive)]
enum LocalizerStatus
{
	INVALID = 0,
	NOT_INITIALIZED = 1,
	WARMING_UP_IMU = 2,
	CALIBRATING_IMU = 3,
	RUNNING = 4,
	FAULT_NO_IMU = 5
}

#[repr(u8)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, TryFromPrimitive, IntoPrimitive)]
#[derive(EnumIter)]
pub enum OctoQuadRegisters {
	CHIP_ID = 0x00,
	FIRMWARE_VERSION_MAJOR = 0x01,
	FIRMWARE_VERSION_MINOR = 0x02,
	FIRMWARE_VERSION_ENGINEERING = 0x03,
	COMMAND = 0x04,
	COMMAND_DAT_0 = 0x05,
	COMMAND_DAT_1 = 0x06,
	COMMAND_DAT_2 = 0x07,
	COMMAND_DAT_3 = 0x08,
	COMMAND_DAT_4 = 0x09,
	COMMAND_DAT_5 = 0x0A,
	COMMAND_DAT_6 = 0x0B,

	LOCALIZER_YAW_AXIS = 0x0C,
	LOCALIZER_STATUS = 0x0D,
	LOCALIZER_VX = 0x0E,
	LOCALIZER_VY = 0x10,
	LOCALIZER_VH = 0x12,
	LOCALIZER_X = 0x14,
	LOCALIZER_Y = 0x16,
	LOCALIZER_H = 0x18,
	LOCALIZER_CRC16 = 0x1A,

	ENCODER_0_POSITION = 0x1C,
	ENCODER_1_POSITION = 0x20,
	ENCODER_2_POSITION = 0x24,
	ENCODER_3_POSITION = 0x28,
	ENCODER_4_POSITION = 0x2C,
	ENCODER_5_POSITION = 0x30,
	ENCODER_6_POSITION = 0x34,
	ENCODER_7_POSITION = 0x38,

	ENCODER_0_VELOCITY = 0x3C,
	ENCODER_1_VELOCITY = 0x3E,
	ENCODER_2_VELOCITY = 0x40,
	ENCODER_3_VELOCITY = 0x42,
	ENCODER_4_VELOCITY = 0x44,
	ENCODER_5_VELOCITY = 0x46,
	ENCODER_6_VELOCITY = 0x48,
	ENCODER_7_VELOCITY = 0x4A,

	ENCODER_DATA_CRC16 = 0x4C,
	UNKNOWN = 0x4E
}
#[derive(PartialEq, Eq, Copy, Clone)]
pub struct ReadMode(pub u8);
bitflags! {
    impl ReadMode: u8 {
        const LOCALIZER = 0b00000001;
        const POSITIONS = 0b00000010;
        const VELOCITY  = 0b00000100;
    }
}

impl ReadMode {
	const fn valid(&self) -> bool {
		if self.bits() == 0 {
			return false
		}
		if self.bits() == (Self::LOCALIZER.bits() | Self::VELOCITY.bits()) {
			return false
		}
		true
	}
}
impl OctoQuadRegisters {
	const fn min(&mut self, other: Self) {
		if other.addr() < self.addr() {
			*self = other
		}
	}
	const fn max(&mut self, other: Self) {
		if other.addr() > self.addr() {
			*self = other
		}
	}
	const fn get_from_readmode(rm: ReadMode) -> (Self, Self) {
		let mut start = UNKNOWN;
		let mut end = CHIP_ID;
		if rm.contains(ReadMode::LOCALIZER) {
			start.min(LOCALIZER_STATUS);
			end.max(LOCALIZER_CRC16);
		}
		if rm.contains(ReadMode::POSITIONS) {
			start.min(ENCODER_0_POSITION);
			end.max(ENCODER_7_POSITION);
		}
		if rm.contains(ReadMode::VELOCITY) {
			start.min(ENCODER_0_VELOCITY);
			end.max(ENCODER_DATA_CRC16);
		}
		(start, end)
	}
	const fn addr(&self) -> u8 {*self as u8}
	const fn get_len(&self) -> u8 {
		match self {
			CHIP_ID
			| FIRMWARE_VERSION_MAJOR
			| FIRMWARE_VERSION_MINOR
			| FIRMWARE_VERSION_ENGINEERING
			| COMMAND
			| COMMAND_DAT_0
			| COMMAND_DAT_1
			| COMMAND_DAT_2
			| COMMAND_DAT_3
			| COMMAND_DAT_4
			| COMMAND_DAT_5
			| COMMAND_DAT_6
			| LOCALIZER_YAW_AXIS
			| LOCALIZER_STATUS => 1,

			LOCALIZER_VX
			| LOCALIZER_VY
			| LOCALIZER_VH
			| LOCALIZER_X
			| LOCALIZER_Y
			| LOCALIZER_H
			| LOCALIZER_CRC16
			| ENCODER_0_VELOCITY
			| ENCODER_1_VELOCITY
			| ENCODER_2_VELOCITY
			| ENCODER_3_VELOCITY
			| ENCODER_4_VELOCITY
			| ENCODER_5_VELOCITY
			| ENCODER_6_VELOCITY
			| ENCODER_7_VELOCITY
			| ENCODER_DATA_CRC16 => 2,

			ENCODER_0_POSITION
			| ENCODER_1_POSITION
			| ENCODER_2_POSITION
			| ENCODER_3_POSITION
			| ENCODER_4_POSITION
			| ENCODER_5_POSITION
			| ENCODER_6_POSITION
			| ENCODER_7_POSITION => 4,

			UNKNOWN => 0,
		}
	}
}