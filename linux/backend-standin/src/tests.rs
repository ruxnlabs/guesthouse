use super::*;

fn map(space: SpaceId, memory: MemoryId, address: u64, length: u64) -> MapRequest {
    MapRequest {
        space,
        memory,
        offset: 0,
        length,
        address,
        small_pages: false,
        gpu_cached: false,
        readable: true,
        writable: true,
        executable: false,
        memory_type: guesthouse_backend::MapMemoryType::Default,
        driver_protection: 0,
    }
}

#[test]
fn mapping_refuses_taken_addresses() {
    let mut gpu = StandIn::new();
    let space = gpu.create_address_space(&[GpuRange { start: 0, end: 0x10000 }]).unwrap();
    let (memory, _) = gpu.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
    gpu.map(&map(space, memory, 0x1000, 0x1000)).unwrap();
    assert!(gpu.map(&map(space, memory, 0x1800, 0x1000)).is_err());
    assert!(gpu.map(&map(space, memory, 0x800, 0x1000)).is_err());
    assert!(gpu.map(&map(space, memory, 0x2000, 0x1000)).is_ok());
}

#[test]
fn mapping_refuses_addresses_outside_the_ranges() {
    let mut gpu = StandIn::new();
    let space = gpu.create_address_space(&[GpuRange { start: 0x1000, end: 0x2000 }]).unwrap();
    let (memory, _) = gpu.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
    assert!(gpu.map(&map(space, memory, 0x2000, 0x10)).is_err());
}

#[test]
fn private_data_describes_size_and_surface() {
    let mut private = vec![0; 17];
    private[..8].copy_from_slice(&0x20000u64.to_le_bytes());
    private[8] = 16;
    private[12] = 8;
    let shape = StandIn::new().describe_allocation(&private);
    assert_eq!(shape.size, 0x20000);
    assert_eq!(shape.surface.map(|surface| surface.pitch), Some(64));
    assert_eq!(StandIn::new().describe_allocation(b"short").size, DEFAULT_SIZE);
}
