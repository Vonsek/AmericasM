use americasm_assetconv::{
    collision::{Primitive, read_ybn},
    rsc::{SYS_BASE, write_f32, write_u16, write_u32, write_u64},
};

fn file(mut sys: Vec<u8>) -> Vec<u8> {
    sys.resize(2048, 0);
    let mut out = b"RSC7".to_vec();
    for x in [43u32, 1 << 25, 0] {
        out.extend(x.to_le_bytes());
    }
    let len = u16::try_from(sys.len()).unwrap();
    out.push(1);
    out.extend(len.to_le_bytes());
    out.extend((!len).to_le_bytes());
    out.extend(sys);
    out
}

fn fixture() -> Vec<u8> {
    let mut d = vec![0; 2048];
    d[16] = 10;
    for (p, value) in [
        (112, 176),
        (120, 192),
        (144, 256),
        (176, 320),
        (320 + 136, 704),
        (320 + 176, 752),
        (320 + 240, 784),
        (320 + 280, 800),
    ] {
        write_u64(&mut d, p, SYS_BASE + value);
    }
    write_u32(&mut d, 160, 0x10001);
    // Rotate about Z and translate. The final column is padding.
    for (i, v) in [
        0.,
        1.,
        0.,
        f32::NAN,
        -1.,
        0.,
        0.,
        0.,
        0.,
        0.,
        1.,
        0.,
        10.,
        -5.,
        20.,
        0.,
    ]
    .into_iter()
    .enumerate()
    {
        write_f32(&mut d, 192 + i * 4, v);
    }
    write_u32(&mut d, 256, 12);
    write_u32(&mut d, 260, 32);
    d[336] = 8;
    for pos in [132, 208] {
        write_u32(&mut d, 320 + pos, 4);
    }
    write_u32(&mut d, 320 + 212, 2);
    for (i, v) in [0.25, 0.5, 2., 0., 2., 3., 1.].into_iter().enumerate() {
        write_f32(&mut d, 320 + 144 + i * 4, v);
    }
    for (i, v) in [-8i16, -6, 0, 4, -6, 0, 4, 0, 0, 4, 0, 1]
        .into_iter()
        .enumerate()
    {
        d[752 + i * 2..754 + i * 2].copy_from_slice(&v.to_le_bytes());
    }
    write_f32(&mut d, 704, 4.5);
    for (i, v) in [0, 1, 2, 65535, 65535, 65535].into_iter().enumerate() {
        write_u16(&mut d, 708 + i * 2, v);
    }
    write_u32(&mut d, 720, 3);
    for (i, v) in [0, 1, 2, 3].into_iter().enumerate() {
        write_u16(&mut d, 724 + i * 2, v);
    }
    d[608] = 2;
    write_u64(&mut d, 784, 63);
    write_u64(&mut d, 792, 707);
    d[801] = 1;
    d
}

#[test]
fn reads_composite_coordinates_and_primitive_tags() {
    let chunks = read_ybn(&file(fixture())).unwrap();
    assert_eq!(chunks.len(), 1);
    let chunk = &chunks[0];
    assert_eq!(chunk.filter, [12, 32]);
    assert_eq!(
        chunk.positions,
        [
            [10., -5., 21.],
            [10., -2., 21.],
            [7., -2., 21.],
            [7., -2., 23.]
        ]
    );
    assert_eq!(chunk.faces[0].shape, Primitive::Triangle([0, 1, 2]));
    assert_eq!(chunk.faces[1].shape, Primitive::Box([0, 1, 2, 3]));
    assert_eq!(chunk.faces[0].material, 63);
    assert_eq!(chunk.faces[1].material, 707);
}

#[test]
fn invalid_collision_references_fail_before_emission() {
    for (index, value) in [
        (16, 6),
        (176, 0),
        (336, 3),
        (320 + 132, 5),
        (320 + 212, u32::MAX),
        (704, 6),
        (708, 7),
        (716, 2),
        (730, 70),
        (192, f32::NAN.to_bits()),
        (320 + 144, 0),
        (320 + 164, f32::INFINITY.to_bits()),
        (800, 2),
    ] {
        let mut d = fixture();
        write_u32(&mut d, index, value);
        assert!(read_ybn(&file(d)).is_err(), "accepted {index}: {value}");
    }
}
