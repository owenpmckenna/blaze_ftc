use crate::serialization::packet::{Packet, Packets};
use crossbeam_channel::{Receiver, RecvError, Sender, select, unbounded};
use std::io::Write;
use std::panic::UnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::{thread};
use thread_priority::{get_current_thread_priority, set_current_thread_priority, ThreadPriority};
use crate::catch;

const BYTES_PER_SEC: f64 = 460800f64 / 10f64;
const BYTES_PER_MILLIS: f64 = BYTES_PER_SEC / 1000f64;
static USE: AtomicU64 = AtomicU64::new(0);
pub static SEND_SATURATION_0: AtomicU64 = AtomicU64::new(0);//fraction. when using this, conv to f32/64 and div by 256
pub static SEND_SATURATION_1: AtomicU64 = AtomicU64::new(0);
const PERCENTAGE: f64 = 0.002;//not a percentage, it's out of SendSaturationType::MAX
//something is scuffed. we were seeing like, 200% write speeds that *cannot* happen.

//~ 43 bytes per millis
pub fn generate_write_threads<T>(mut port: T, running: &'static AtomicBool) -> Sender<Packets>
where
    T: Write + Send + 'static + UnwindSafe,
{
    let atomic = USE.fetch_add(1, Ordering::SeqCst);
    let mut packet = 0;
    let (write_sender, write_receiver) = unbounded::<Packets>();
    thread::spawn(move || {
        catch(move || {
            {
                let core_ids = core_affinity::get_core_ids().unwrap();
                let worked = core_affinity::set_for_current(core_ids[1]);
                log::info!("write thread just attempted to pin to core {}. return: {}", core_ids[1].id, worked);
                log::info!("just set read thread priority: old: {:?} err: {:?}, new: {:?}",
                    get_current_thread_priority().expect("could not get thread priority read"),
                    set_current_thread_priority(ThreadPriority::Max),
                    get_current_thread_priority().expect("could not get thread priority read - 2"),
                );
            }
            let mut start = Instant::now();
            let mut lens = [(Instant::now(), 0usize); 100];
            let mut lens_id = 0usize;
            while running.load(Ordering::SeqCst) {
                let x = match write_receiver.recv() {
                    Ok(it) => it,
                    Err(it) => {
                        log::info!("RECV ERROR: {}", it);
                        return;
                    }
                };
                log::trace!(
                    "writing {} packets: ref num:{} len:{}, command:{}",
                    x.len(),
                    x[0].reference_number,
                    x[0].packet_length,
                    x[0].payload_data
                );
                let datas: Vec<u8> = Packet::conv_byte_vec(x);
                log::trace!("-EVADEBUG- write bytes to lynx: {:?}", datas);
                let len = datas.len();
                port.write_all(datas.as_slice()).expect("couldn't write data to SerialPort");

                lens[lens_id % lens.len()] = (Instant::now(), len);
                lens_id += 1;
                const WINDOW: u64 = 10;
                const LIMIT: Duration = Duration::from_millis(WINDOW);
                let mut bytes_sent_in_duration = 0;
                for i in lens {
                    if i.0.elapsed() > LIMIT {
                        continue
                    }
                    bytes_sent_in_duration += i.1;
                }
                let avg_saturation = (bytes_sent_in_duration as f64 / WINDOW as f64) / BYTES_PER_MILLIS;
                /*let elapsed = start.elapsed();
                let ms = elapsed.as_secs_f64() * 1000.0 + elapsed.subsec_micros() as f64 / 1000.0;
                let bytes_per_millis = datas.len() as f64 / ms;
                let saturation = bytes_per_millis / BYTES_PER_MILLIS;
                let avg_saturation = saturation * PERCENTAGE
                    + f64::from_bits(SEND_SATURATION.load(Ordering::SeqCst)) * (1.0 - PERCENTAGE);*/
                if atomic == 0 {
                    SEND_SATURATION_0.store(avg_saturation.to_bits(), Ordering::SeqCst)
                } else {
                    SEND_SATURATION_1.store(avg_saturation.to_bits(), Ordering::SeqCst)
                }
                if packet % 2000 == 0 {

                }
                packet += 1;
                start = Instant::now();
            }
        }, "hw send");
    });
    write_sender
}
