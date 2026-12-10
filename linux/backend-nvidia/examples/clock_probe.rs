//! `clock_probe`: times the card's clock read on the host's real card with no guest. The guest's
//! clock calibration query is answered with this read, so a slow read is a slow answer.
//!
//! `clock_probe [reads] [gap in microseconds] [page]` prints how long the reads took, and when the
//! slow ones fell: through the RM, or with `page` from the doorbell's page as the backend reads it
//! once a channel is made. It first prints how far the two readings are apart.

#[cfg(target_os = "linux")]
fn main() {
    use guesthouse_backend_nvidia::profile::{
        ADA, AMPERE, BLACKWELL, TURING, host_branch, host_branch_of_version,
    };
    use guesthouse_backend_nvidia::rm::Rm;
    use guesthouse_backend_nvidia::rm::device::Device;
    use guesthouse_backend_nvidia::rm::linux::LinuxRm;
    use std::time::{Duration, Instant};

    let reads: usize = std::env::args().nth(1).and_then(|count| count.parse().ok()).unwrap_or(20_000);
    let gap = Duration::from_micros(std::env::args().nth(2).and_then(|gap| gap.parse().ok()).unwrap_or(100));
    let version = std::fs::read_to_string("/sys/module/nvidia/version").expect("the NVIDIA module's version");
    let version = version.trim();
    let sizes = host_branch(host_branch_of_version(version)).expect("a profile for this driver branch");
    let rm = LinuxRm::open_card(version, sizes, 0).expect("the card's device files open");
    let mut device = Device::open(rm, sizes).expect("client, device and subdevice");

    // The page a channel's doorbell is on also has the card's timer. A channel's making maps it,
    // through the usermode class of the card's generation: the RM refuses the others.
    let (class, usermode) = [BLACKWELL, ADA, AMPERE, TURING]
        .iter()
        .find_map(|generation| {
            let made = device.alloc(device.subdevice, generation.usermode_class, &mut []);
            made.ok().map(|usermode| (generation.usermode_class, usermode))
        })
        .expect("a usermode class this card takes");
    device.rm.map_doorbell(device.subdevice, usermode).expect("the doorbell's page maps");
    println!("usermode class {class:#x}");
    let apart: Vec<i128> = (0..5)
        .map(|_| {
            let asked = device.gpu_time_from_rm().expect("the card's clock");
            let read = device.rm.read_gpu_timer().expect("the timer on the doorbell's page");
            i128::from(read) - i128::from(asked)
        })
        .collect();
    println!("the page's timer, less the RM's answer just before it, in nanoseconds: {apart:?}");

    let from_page = std::env::args().nth(3).as_deref() == Some("page");
    println!("reading {}", if from_page { "the page" } else { "through the RM" });
    let started = Instant::now();
    let mut took = Vec::with_capacity(reads);
    let mut slow = Vec::new();
    for _ in 0..reads {
        let before = Instant::now();
        if from_page { device.gpu_time() } else { device.gpu_time_from_rm() }.expect("the card's clock");
        let micros = before.elapsed().as_micros() as u64;
        if micros >= 1000 {
            slow.push((before.duration_since(started).as_millis(), micros));
        }
        took.push(micros);
        std::thread::sleep(gap);
    }
    let seconds = started.elapsed().as_secs_f64();
    took.sort_unstable();
    let at = |part: f64| took[((took.len() - 1) as f64 * part) as usize];
    println!(
        "{reads} reads in {seconds:.1} s: median {} µs, 99th in a hundred {} µs, longest {} µs, {} of 1 ms or more",
        at(0.5),
        at(0.99),
        at(1.0),
        slow.len()
    );
    let shown: Vec<String> = slow.iter().take(40).map(|(at, micros)| format!("{at}:{micros}")).collect();
    println!("slow reads, ms since the start:µs  {}", shown.join(" "));
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("clock_probe runs on Linux only.");
    std::process::exit(1);
}
