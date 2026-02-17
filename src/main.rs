use clap::Parser;
use log::error;

use my_vhost_user_server::{start_backend, BlkConfiguration};

#[derive(Parser, Debug)]
#[command(name = "vhost-user-blk", about = "vhost-user block device backend")]
struct Args {
    /// Path to the vhost-user Unix socket
    #[arg(long)]
    socket_path: String,

    /// Path to the disk image file
    #[arg(long)]
    disk_image: String,

    /// Open disk image in read-only mode
    #[arg(long, default_value_t = false)]
    read_only: bool,

    /// Number of virtio queues
    #[arg(long, default_value_t = 1)]
    num_queues: usize,

    /// Pin worker thread to this CPU core
    #[arg(long)]
    cpu_pin: Option<usize>,

    /// Number of poll spins before re-enabling notifications (0 = disabled)
    #[arg(long, default_value_t = 0)]
    poll_count: u32,
}

fn main() {
    env_logger::init();
    let args = Args::parse();

    // CPU pinning via sched_setaffinity
    if let Some(cpu) = args.cpu_pin {
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu, &mut set);
            let ret = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
            if ret != 0 {
                error!("failed to pin to CPU {}: {}", cpu, std::io::Error::last_os_error());
                std::process::exit(1);
            }
            log::info!("pinned to CPU {}", cpu);
        }
    }

    let config = BlkConfiguration {
        socket_path: args.socket_path,
        disk_image: args.disk_image,
        read_only: args.read_only,
        num_queues: args.num_queues,
        poll_count: args.poll_count,
    };

    if let Err(e) = start_backend(&config) {
        error!("backend failed: {}", e);
        std::process::exit(1);
    }
}
