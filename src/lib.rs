pub mod backend;
pub mod block_io;
pub mod virtio_blk;

use std::sync::{Arc, RwLock};

use log::{error, info};
use vhost_user_backend::VhostUserDaemon;
use vm_memory::{GuestMemoryAtomic, GuestMemoryMmap};

use crate::backend::VhostUserBlkBackend;
use crate::block_io::BlockDevice;

#[derive(Debug)]
pub struct BlkConfiguration {
    pub socket_path: String,
    pub disk_image: String,
    pub read_only: bool,
    pub num_queues: usize,
    pub poll_count: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("failed to open disk image: {0}")]
    OpenDisk(#[from] std::io::Error),
    #[error("daemon error: {0}")]
    Daemon(String),
}

pub fn start_backend(config: &BlkConfiguration) -> Result<(), BackendError> {
    loop {
        let disk = BlockDevice::open(&config.disk_image, config.read_only)?;
        info!(
            "opened disk image: {} ({} bytes, read_only={}, queues={}, poll_count={})",
            config.disk_image,
            disk.disk_size(),
            config.read_only,
            config.num_queues,
            config.poll_count,
        );

        let backend = Arc::new(RwLock::new(VhostUserBlkBackend::new(
            disk,
            config.num_queues,
            config.poll_count,
        )));

        let mut daemon = VhostUserDaemon::new(
            "vhost-user-blk".to_string(),
            backend,
            GuestMemoryAtomic::new(GuestMemoryMmap::new()),
        )
        .map_err(|e| BackendError::Daemon(format!("{}", e)))?;

        info!("waiting for QEMU connection on {}", config.socket_path);

        match daemon.serve(&config.socket_path) {
            Ok(()) => {
                info!("QEMU disconnected, restarting...");
            }
            Err(e) => {
                error!("daemon serve error: {}, restarting...", e);
            }
        }
    }
}
