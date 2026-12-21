use std::cmp::PartialEq;
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicI32, AtomicPtr, AtomicU32, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use atomptr::AtomPtr;
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender};
use num_traits::real::Real;
use wait_on_address::AtomicWait;
use crate::control::hardware::Direction::{Backwards, Forwards};
use crate::sdk_proxy::proxy::Proxy;
use crate::serialization::command::Command::LynxCommand;
use crate::serialization::command_utils::Module;
use crate::serialization::lynx_commands::base_lynx_command::LynxCommand::{LynxGetBulkDataCommand, LynxGetBulkDataResponse, LynxSetMotorChannelModeCommand, LynxSetMotorPowerCommand, LynxSetServoPulseWidthCommand};
use crate::serialization::lynx_commands::base_lynx_command::LynxCommandData;
use crate::serialization::lynx_commands::lynx_commands::{DcMotorRunMode, DcMotorZeroPowerBehavior, LynxGetBulkDataCommandData, LynxGetBulkDataResponseData, LynxSetMotorChannelModeCommandData, LynxSetMotorPowerCommandData, LynxSetServoPulseWidthCommandData};
use crate::serialization::packet::{Packet, Packets};
use crate::{HUB_0, HUB_1};
use crate::sdk_proxy::send_proxy::register_packet;
use crate::sdk_proxy::send_proxy::register_packets;
use crate::serialization::command::Command;
use crate::telemetry::telemetry::get_allowed_to_send_dangerous_packets;

///this should be on by default, it represents whether we do motor power caching or not.
/// it should only be turned off for debugging purposes, where you want to test worst-case timing
pub static DO_MOTOR_CACHING: AtomicBool = AtomicBool::new(true);
pub static MOTOR_CACHING_THRESHOLD: AtomicU32 = AtomicU32::new(50);
type Data = LynxGetBulkDataResponseData;
#[derive(Debug)]
pub struct LynxHub {
    pub module: Module,
    last_motor_powers: [AtomicI32; 4],
    ///true = forward
    motor_directions: [AtomicBool; 4],
    motor_zero_power_behaviors: [AtomicU8; 4],
    motor_modes: [AtomicU8; 4],
    pub(crate) is_over_rs: Option<(Sender<()>, Receiver<()>)>,
    pub sender: Sender<Packets>,
    pub sdk_proxy: UnderlyingHw,
    pub receiver: Receiver<Packet>,
    last_packet: AtomPtr<(Packet, Instant, bool, bool)>,
    last_packet_rec: AtomPtr<(Packet, Instant)>,
    last_lockout_reset: AtomPtr<Instant>,
}
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Direction {
    Forwards,
    Backwards
}
#[derive(Debug)]
pub enum UnderlyingHw {
    DirectProxy(Proxy),
    OtherHub(&'static LynxHub)
}
impl Direction {
    fn mult(&self) -> f32 {
        match self {
            Forwards => {1.0}
            Backwards => {-1.0}
        }
    }
}

impl LynxHub {
    pub fn new(module: Module, out: Sender<Packets>, sdk_proxy: UnderlyingHw, receiver: Receiver<Packet>, is_over_rs: bool) -> LynxHub {
        let bd = bounded(1);
        bd.0.send(()).expect("couldn't put RS485 clean flag");
        LynxHub {
            module,
            last_motor_powers: [AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0)],
            motor_directions: [AtomicBool::new(true), AtomicBool::new(true), AtomicBool::new(true), AtomicBool::new(true)],
            sender: out,
            sdk_proxy,
            receiver,
            motor_zero_power_behaviors: [AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0)],
            motor_modes: [AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0)],
            is_over_rs: match is_over_rs {
                true => {Some(bd)}
                false => {None}
            },
            last_packet: AtomPtr::new((Packet::null(), Instant::now(), get_allowed_to_send_dangerous_packets(), false)),
            last_packet_rec: AtomPtr::new((Packet::null(), Instant::now())),
            last_lockout_reset: AtomPtr::new(Instant::now()),
        }
    }
    pub fn get_motor_direction(&self, motor: usize) -> Direction {
        if self.motor_directions[motor].load(Ordering::SeqCst) {
            Forwards
        } else {Backwards}
    }
    pub fn is_over_rs485(&self) -> bool {
        self.is_over_rs.is_some()
    }
    pub fn should_consume(&self, data: &Packet) -> Option<Data> {
        if data.src_module_addr == self.module.module_addr {
            match &data.payload_data {
                LynxCommand(it) => {
                    match it.command {
                        LynxGetBulkDataResponse(mut it) => {
                            for i in 0..self.motor_directions.len() {
                                if self.get_motor_direction(i) == Backwards {
                                    it.motors[i].position *= -1;
                                    it.motors[i].velocity *= -1;
                                }
                            }
                            Some(it)
                        }
                        _ => None
                    }
                }
                _ => { None }
            }
        } else { None }
    }
    pub fn notify_receive_packet(&'static self, pack: &Packet) {
        if let Some(w) = &self.is_over_rs {
            if w.0.is_full() {
                log::info!("already have data in rs485 unblocker!")
            } else {
                w.0.send(()).expect("could not send rs485 unblocker");
            }
            log::trace!("notify all called! is full? {}", w.0.is_full());
            self.last_packet_rec.swap((pack.clone(), Instant::now()));
        }
    }
    pub fn notify_send_packet(&'static self, pck: &Packet) {
        if let Some(w) = &self.is_over_rs {
            log::trace!("maybe going to wait on rs485, nm:{}, data:{}", pck.message_number, pck.payload_data);
            match w.1.recv_timeout(Duration::from_millis(25)) {
                Ok(_) => {}
                Err(it) => {
                    if it.is_disconnected() {
                        panic!("ERROR: RS485 WAKEUP DISCONNECTED! THIS SHOULD NOT HAPPEN! NOTIFY MAINTAINER")
                    }
                    let last_reset = self.last_lockout_reset.swap(Instant::now());
                    let last = self.last_packet.get_ref();
                    let last_rec = self.last_packet_rec.get_ref();
                    log::info!("Error trying to send on RS485! {}, us: {}, last packet: {}, elapsed: {} ms, last packet sent during opmode: {}, two packets ago during opmode: {}, last packet rec: {}, elapsed: {}",
                        it, pck, last.0, last.1.elapsed().as_millis(), last.2, last.3, last_rec.0, last_rec.1.elapsed().as_millis());
                    if last_reset.elapsed().as_millis() > 25 {
                        log::info!("just continuing despite lockout! check:{}", pck.checksum)
                        //Just continue. The packet will be written to the line.
                    } else {
                        log::info!("last reset recent. Going into another notify send loop. check:{}", pck.checksum);
                        self.notify_send_packet(pck);
                        return;
                    }
                }
            };
            log::trace!("done waiting on rs485, nm:{}", pck.message_number);
            let (_, _, prev_during_run, _) = *self.last_packet.get_ref();
            self.last_packet.swap((pck.clone(), Instant::now(), get_allowed_to_send_dangerous_packets(), prev_during_run));
        }
    }
    fn prepare_send_packet(&'static self, mut packet: Packet) -> (Packet, u8) {
        let proxy = self.get_proxy();
        let num = register_packet(&proxy.message_list);
        packet.message_number = num;
        packet.reference_number = num;
        packet.checksum = packet.checksum();
        (packet, num)
    }
    pub fn send_prepared_packet(&'static self, packet: Packet) {
        log::trace!("waiting for packet: d:{} --- {}", packet.dest_module_addr, packet);
        self.notify_send_packet(&packet);
        log::trace!("done waiting for packet: {:?}", packet.dest_module_addr);
        self.sender.send(packet.into()).expect("could not send packet in hub!");
    }
    pub fn send_packet(&'static self, packet: Packet) -> u8 {
        let (packet, num) = self.prepare_send_packet(packet);
        self.send_prepared_packet(packet);
        num
    }

    fn prepare_send_packets(&'static self, packets: &mut Packets) {
        let proxy = self.get_proxy();
        let num = register_packets(&proxy.message_list, packets.len() as u8);
        for i in 0..packets.len() {
            packets[i].message_number = num[i];
            packets[i].reference_number = num[i];
            packets[i].checksum = packets[i].checksum();
        }
    }
    pub fn send_packets(&'static self, mut packets: Packets) -> Option<()> {
        if self.is_over_rs.is_some() {
            return None
        }
        self.prepare_send_packets(&mut packets);
        self.sender.send(packets).expect("could not send packets in hub!");
        Some(())
    }
    pub fn get_proxy(&'static self) -> &'static Proxy {
        match &self.sdk_proxy {
            UnderlyingHw::DirectProxy(it) => it,
            UnderlyingHw::OtherHub(it) => it.get_proxy()
        }
    }
    ///construct and then send a lynx command packet. return the message number the response will have
    pub fn send_lynx_packet(&'static self, lynx_command: crate::serialization::lynx_commands::base_lynx_command::LynxCommand) -> u8 {
        let resp = LynxCommand(LynxCommandData { module: &self.module, command: lynx_command });
        let packet = Packet::new_full(resp, self.module.module_addr, 0, 0, 0);
        log::trace!("lynx writing packet {}", packet);
        self.send_packet(packet)
    }
    ///then call hub.send_prepared_packet(packet);
    pub fn prepare_send_lynx_packet(&'static self, lynx_command: crate::serialization::lynx_commands::base_lynx_command::LynxCommand) -> (Packet, u8) {
        let resp = LynxCommand(LynxCommandData { module: &self.module, command: lynx_command });
        let packet = Packet::new_full(resp, self.module.module_addr, 0, 0, 0);
        log::trace!("lynx writing packet {}", packet);
        self.prepare_send_packet(packet)
    }
    pub fn send_lynx_packets(&'static self, lynx_command: Vec<crate::serialization::lynx_commands::base_lynx_command::LynxCommand>) -> Option<()> {
        let packets: Vec<Packet> = lynx_command.into_iter().map(|it| {
            let resp = LynxCommand(LynxCommandData { module: &self.module, command: it });
            Packet::new_full(resp, self.module.module_addr, 0, 0, 0)
        }).collect();
        log::trace!("lynx writing packets {}", packets.len());
        self.send_packets(packets)
    }
    pub fn send_motor_command(&'static self, motor: u8, mut power: f32) {
        power = self.get_motor_direction(motor as usize).mult() * power;
        if power.abs() > 1.0 {
            log::trace!("attempted to fire motor w/ power > 1");
            power = if power > 1.0 {1.0} else {-1.0};
        }
        let calculated = (power * (i16::MAX as f32)) as i16;
        self.send_motor_command_i16(motor, calculated);
    }
    pub fn send_motor_command_i16(&'static self, motor: u8, power: i16) {
        let old_power = self.last_motor_powers[motor as usize].load(Ordering::SeqCst);
        if DO_MOTOR_CACHING.load(Ordering::SeqCst) {
            if old_power.abs_diff(power as i32) <= MOTOR_CACHING_THRESHOLD.load(Ordering::SeqCst) {
                if !(power == 0 && old_power != 0) {
                    return; //don't need to send this it's literally the same value!
                }
            }
        }
        self.last_motor_powers[motor as usize].store(power as i32, Ordering::SeqCst);
        let lynx_command = LynxSetMotorPowerCommand(LynxSetMotorPowerCommandData { motor, power});
        self.send_lynx_packet(lynx_command);
        //let packet = Packet::new(lynx_command.to_command(&self.module), self.module.module_addr, 0);
        //self.send_packet(packet);
    }
    pub fn send_motor_commands(&'static self, mut power: [f64; 4]) -> Option<()> {
        let mut out_power = [None; 4];
        for i in 0..4 {
            if power[i].is_finite() {
                power[i] = self.get_motor_direction(i).mult() as f64 * power[i].clamp(-1.0, 1.0);
                out_power[i] = Some((power[i] * (i16::MAX as f64)) as i16);
            }
        }
        self.send_motor_commands_i16(&out_power)
    }
    pub fn send_motor_commands_i16(&'static self, power: &[Option<i16>]) -> Option<()> {
        let packets: Vec<crate::serialization::lynx_commands::base_lynx_command::LynxCommand> = power.into_iter().enumerate().filter_map(|(i, power)| {
            let power = if let Some(it) = power {*it} else {
                return None;
            };
            let last_power = self.last_motor_powers[i].load(Ordering::SeqCst);
            if last_power.abs_diff(power as i32) <= MOTOR_CACHING_THRESHOLD.load(Ordering::SeqCst) {
                //always actually pass on 0 values to shut motors off
                if !(power == 0 && last_power != 0) && DO_MOTOR_CACHING.load(Ordering::SeqCst) {
                    return None; //don't need to send this it's the same value!
                }
            }
            self.last_motor_powers[i].store(power as i32, Ordering::SeqCst);
            Some(LynxSetMotorPowerCommand(LynxSetMotorPowerCommandData { motor: i as u8, power }))
        }).collect();
        if packets.len() == 0 {
            return Some(())
        }
        self.send_lynx_packets(packets)
    }
    ///here be dragons! This is an entirely untested method, so... idk just don't expect this to work at all.
    pub fn send_servo_command(&'static self, servo: u8, position: f32) {
        let pwm = position * 1800.0 + 600.0;//these taken from the default pwm values. I think
        let pwm = 65535_f32.min(pwm).max(1_f32) as u16;
        let lynx_command = LynxSetServoPulseWidthCommand(LynxSetServoPulseWidthCommandData { servo, pulse_width: pwm});
        self.send_lynx_packet(lynx_command);
    }
    pub fn send_bulk_read(&'static self) {
        let lynx_command = LynxGetBulkDataCommand(LynxGetBulkDataCommandData {});
        self.send_lynx_packet(lynx_command);
    }
    pub fn set_direction(&self, motor: u8, direction: Direction) {
        self.motor_directions[motor as usize].store(direction == Forwards, Ordering::SeqCst);
    }

    pub fn set_zero_power_behavior(&'static self, motor: u8, zpb: DcMotorZeroPowerBehavior) {
        self.set_behavior(motor, self.get_motor_mode(motor), zpb);
    }
    pub fn set_motor_mode(&'static self, motor: u8, mode: DcMotorRunMode) {
        self.set_behavior(motor, mode, self.get_zero_power_behavior(motor));
    }
    pub fn set_behavior(&'static self, motor: u8, run_mode: DcMotorRunMode, zero_power_behavior: DcMotorZeroPowerBehavior) {
        let lynx_command = LynxSetMotorChannelModeCommand(LynxSetMotorChannelModeCommandData {
            motor,
            run_mode,
            zero_power_behavior,
        });
        self.send_lynx_packet(lynx_command);

        self.set_motor_mode_inner_(motor, run_mode);
        self.set_zero_power_behavior_inner_(motor, zero_power_behavior);
    }
    ///Returns whether the packet was actually sent
    pub(crate) fn send_from_sdk(&'static self, packet: Packet, from_another_proxy: Option<&'static LynxHub>) -> bool {
        //this function sends on data we just got from the sdk. it's here because the ex hub may not
        //have the same underlying serial port as the ctrl hub, so we determine which one to look at
        //and call it.
        match &self.sdk_proxy {
            UnderlyingHw::DirectProxy(sdk_proxy) => {
                sdk_proxy.write(packet, from_another_proxy)
            }
            UnderlyingHw::OtherHub(it) => {
                if !it.send_from_sdk(packet, if self.is_over_rs.is_some() {Some(self)} else {None}) {
                    //self.notify_receive_packet(); //TODO
                }
                true
            }
        }
    }
    pub(crate) fn read_for_sdk(&self, len: i32) -> Vec<u8> {
        match &self.sdk_proxy {
            UnderlyingHw::DirectProxy(it) => {it.read(len as usize)}
            UnderlyingHw::OtherHub(it) => {it.read_for_sdk(len)}
        }
    }
    pub fn get_for_id(id: u8) -> &'static LynxHub {
        Self::get_for_id_careful(id).expect("get_for_id_careful found no hub 0!")
    }
    pub fn ctrl_hub_inited() -> bool {
        HUB_0.get().is_some()
    }
    pub fn get_for_id_careful(id: u8) -> Option<&'static LynxHub> {
        if let Some(hub) = HUB_1.get() {
            if hub.module.module_addr == id {
                Some(hub)
            } else {
                Some(HUB_0.get().expect("no hub 0!"))
            }
        } else {
            HUB_0.get()
        }
    }

    pub fn get_zero_power_behavior(&self, motor: u8) -> DcMotorZeroPowerBehavior {
        let num = self.motor_zero_power_behaviors[motor as usize].load(Ordering::SeqCst);
        DcMotorZeroPowerBehavior::try_from(num).expect("invalid zero power behavior")
    }
    pub fn get_motor_mode(&self, motor: u8) -> DcMotorRunMode {
        let num = self.motor_modes[motor as usize].load(Ordering::SeqCst);
        DcMotorRunMode::try_from(num).expect("invalid motor run mode")
    }
    pub fn set_zero_power_behavior_inner_(&self, motor: u8, zpb: DcMotorZeroPowerBehavior) {
        self.motor_zero_power_behaviors[motor as usize].store(zpb as u8, Ordering::SeqCst);
    }
    pub fn set_motor_mode_inner_(&self, motor: u8, mm: DcMotorRunMode) {
        self.motor_modes[motor as usize].store(mm as u8, Ordering::SeqCst);
    }
}