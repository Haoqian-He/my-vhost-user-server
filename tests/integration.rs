// Integration test skeleton for vhost-user-blk backend.
//
// Full integration testing requires QEMU. Manual test steps:
//
// 1. Create test disk:
//    dd if=/dev/zero of=/tmp/test-disk.img bs=1M count=256
//
// 2. Start backend:
//    ./target/release/my-vhost-user-server \
//        --socket-path /tmp/vhost-blk.sock \
//        --disk-image /tmp/test-disk.img
//
// 3. Start QEMU:
//    qemu-system-x86_64 -m 1G \
//        -object memory-backend-file,id=mem,size=1G,mem-path=/dev/shm,share=on \
//        -numa node,memdev=mem \
//        -chardev socket,id=char0,path=/tmp/vhost-blk.sock \
//        -device vhost-user-blk-pci,chardev=char0,id=blk0 -nographic
//
// 4. Guest fio benchmark:
//    fio --name=randread --ioengine=libaio --direct=1 --bs=4k \
//        --iodepth=64 --rw=randread --filename=/dev/vdb --runtime=30

use my_vhost_user_server::block_io::BlockDevice;
use std::io::Write;
use tempfile::NamedTempFile;

#[test]
fn test_block_device_open_and_rw() {
    let mut tmpfile = NamedTempFile::new().unwrap();
    let data = vec![0x55u8; 4096];
    tmpfile.write_all(&data).unwrap();
    tmpfile.flush().unwrap();

    let disk = BlockDevice::open(tmpfile.path(), false).unwrap();
    assert_eq!(disk.disk_size(), 4096);
    assert!(!disk.read_only());

    // Read back
    let mut buf = [0u8; 4096];
    let n = disk.read_at(&mut buf, 0).unwrap();
    assert_eq!(n, 4096);
    assert!(buf.iter().all(|&b| b == 0x55));

    // Write and read back
    let new_data = vec![0xAAu8; 512];
    disk.write_at(&new_data, 0).unwrap();
    disk.flush().unwrap();

    let mut buf2 = [0u8; 512];
    disk.read_at(&mut buf2, 0).unwrap();
    assert!(buf2.iter().all(|&b| b == 0xAA));
}

#[test]
fn test_block_device_read_only() {
    let mut tmpfile = NamedTempFile::new().unwrap();
    tmpfile.write_all(&[0u8; 1024]).unwrap();
    tmpfile.flush().unwrap();

    let disk = BlockDevice::open(tmpfile.path(), true).unwrap();
    assert!(disk.read_only());

    let mut buf = [0u8; 1024];
    disk.read_at(&mut buf, 0).unwrap();
}

#[test]
fn test_block_device_try_clone() {
    let mut tmpfile = NamedTempFile::new().unwrap();
    tmpfile.write_all(&[0xBBu8; 2048]).unwrap();
    tmpfile.flush().unwrap();

    let disk = BlockDevice::open(tmpfile.path(), false).unwrap();
    let cloned = disk.try_clone().unwrap();

    assert_eq!(cloned.disk_size(), disk.disk_size());
    assert_eq!(cloned.read_only(), disk.read_only());
    assert_eq!(cloned.disk_id(), disk.disk_id());
}
