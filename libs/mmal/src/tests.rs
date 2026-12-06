//! Message sizes and field offsets, as the firmware lays them out.

use alloc::vec;

use crate::*;

fn w(m: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([m[at], m[at + 1], m[at + 2], m[at + 3]])
}

#[test]
fn sizes_match_the_firmware() {
    assert_eq!(get_version(1).len(), HEADER_SIZE + 16);
    assert_eq!(
        component_create(1, 0, "ril.video_decode").len(),
        HEADER_SIZE + 4 + 128 + 4
    );
    assert_eq!(port_info_get(1, 2, 3, 0).len(), HEADER_SIZE + 12);
    let port = Port::default();
    assert_eq!(port_info_set(1, 2, &port).len(), HEADER_SIZE + 280);
    assert_eq!(
        port_action(1, 2, &port, action::ENABLE).len(),
        HEADER_SIZE + 76
    );
    let b = BufferFromHost::default();
    assert_eq!(buffer_from_host(1, &b).len(), HEADER_SIZE + 268);
    assert_eq!(
        parameter_set(1, 2, 3, param::ZERO_COPY, &[1, 0, 0, 0]).len(),
        HEADER_SIZE + 20
    );
    for m in [
        get_version(1),
        port_info_set(1, 2, &port),
        buffer_from_host(1, &b),
    ] {
        assert!(m.len() <= MSG_MAX);
        assert_eq!(w(&m, 0), MAGIC);
    }
    assert_eq!(MAGIC, 0x6c61_6d6d);
    assert_eq!(SERVICE, 0x6d6d_616c);
    assert_eq!(encoding::H264, 0x3436_3248);
}

#[test]
fn header_and_create() {
    let m = component_create(7, 3, "ril.video_decode");
    let (h, p) = parse(&m).unwrap();
    assert_eq!((h.kind, h.context, h.status), (msg::COMPONENT_CREATE, 7, 0));
    assert_eq!(w(p, 0), 3);
    assert_eq!(&p[4..20], b"ril.video_decode");
    assert_eq!(p[20], 0);
    // A reply: status, handle, inputs, outputs, clocks.
    let mut r = m[..HEADER_SIZE].to_vec();
    for x in [0u32, 0x1234, 1, 1, 0] {
        r.extend_from_slice(&x.to_le_bytes());
    }
    assert_eq!(
        component_create_reply(&r),
        Ok(Component {
            handle: 0x1234,
            inputs: 1,
            outputs: 1,
            clocks: 0
        })
    );
    // A failed create: its status.
    r[HEADER_SIZE] = 2;
    assert_eq!(component_create_reply(&r), Err(Error::Status(2)));
    // Another type: refused.
    let v = get_version(1);
    assert_eq!(
        component_create_reply(&v),
        Err(Error::Unexpected(msg::GET_VERSION))
    );
    assert_eq!(parse(&[0u8; 30]), Err(Error::BadMagic));
    assert_eq!(parse(&[0u8; 3]), Err(Error::Short));
}

#[test]
fn port_info_round_trip() {
    let port = Port {
        handle: 0x55,
        port_type: port_type::OUTPUT,
        index: 0,
        enabled: false,
        buffer_num_min: 2,
        buffer_size_min: 1 << 20,
        buffer_alignment_min: 16,
        buffer_num_recommended: 4,
        buffer_size_recommended: 3_133_440,
        buffer_num: 4,
        buffer_size: 3_133_440,
        capabilities: 4,
        format: Format {
            es_type: es_type::VIDEO,
            encoding: encoding::I420,
            flags: FORMAT_FLAG_FRAMED,
            video: Video {
                width: 1920,
                height: 1088,
                crop: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                frame_rate: Fract { num: 30, den: 1 },
                par: Fract { num: 1, den: 1 },
                color_space: 0,
            },
            extradata: vec![1, 2, 3],
            ..Format::default()
        },
    };
    // A reply is laid out as the set request after six words (status, component, type, index,
    // found, handle) instead of three: build one from the request.
    let set = port_info_set(9, 0x77, &port);
    let mut reply = set[..HEADER_SIZE].to_vec();
    reply[4..8].copy_from_slice(&msg::PORT_INFO_GET.to_le_bytes());
    for x in [0u32, 0x77, port_type::OUTPUT, 0, 1, 0x55] {
        reply.extend_from_slice(&x.to_le_bytes());
    }
    reply.extend_from_slice(&set[HEADER_SIZE + 12..]);
    assert_eq!(reply.len(), HEADER_SIZE + 292);
    let back = port_info_reply(&reply, msg::PORT_INFO_GET).unwrap();
    assert_eq!(back, port);
    assert_eq!(back.format.video.crop.height, 1080);
    // The audio view of the same bytes.
    let mut f = Format::default();
    let a = Audio {
        channels: 2,
        sample_rate: 44100,
        bits_per_sample: 16,
        block_align: 4,
    };
    f.set_audio(a);
    assert_eq!(f.audio(), a);
}

#[test]
fn buffers_both_ways() {
    let b = BufferFromHost {
        component: 1,
        port: 2,
        client_context: 3,
        data: 4,
        alloc_size: 1 << 20,
        length: 5,
        flags: flag::FRAME_END | flag::KEYFRAME,
        pts: 1_000_000,
        dts: -5,
        short_data: Some(vec![9, 8, 7, 6, 5]),
    };
    let mut m = buffer_from_host(11, &b);
    // The same layout comes back as BUFFER_TO_HOST.
    m[4..8].copy_from_slice(&msg::BUFFER_TO_HOST.to_le_bytes());
    let r = buffer_to_host(&m).unwrap();
    assert_eq!(
        (r.component, r.port, r.client_context, r.data, r.length),
        (1, 2, 3, 4, 5)
    );
    assert_eq!((r.flags, r.pts, r.dts, r.cmd), (b.flags, 1_000_000, -5, 0));
    assert_eq!(r.inline.as_deref(), Some(&[9u8, 8, 7, 6, 5][..]));
    // Fields at their offsets (payload): length 52, flags 60, pts 64, in-message 136.
    let p = &m[HEADER_SIZE..];
    assert_eq!((w(p, 52), w(p, 60), w(p, 136)), (5, b.flags, 5));
    // A long payload: none inline (it goes by bulk).
    let long = BufferFromHost {
        length: 4096,
        short_data: None,
        ..b
    };
    let mut m = buffer_from_host(11, &long);
    m[4..8].copy_from_slice(&msg::BUFFER_TO_HOST.to_le_bytes());
    assert_eq!(buffer_to_host(&m).unwrap().inline, None);
}

#[test]
fn events() {
    // A format-changed event on output 0: sizes, then the format.
    let mut fc = vec![];
    for x in [3_133_440u32, 2, 3_133_440, 4, 0] {
        fc.extend_from_slice(&x.to_le_bytes());
    }
    let f = Format {
        es_type: es_type::VIDEO,
        encoding: encoding::I420,
        video: Video {
            width: 1280,
            height: 720,
            ..Video::default()
        },
        ..Format::default()
    };
    f.encode(&mut fc);
    let mut m = get_version(0)[..HEADER_SIZE].to_vec();
    m[4..8].copy_from_slice(&msg::EVENT_TO_HOST.to_le_bytes());
    for x in [
        0u32,
        port_type::OUTPUT,
        0,
        event::FORMAT_CHANGED,
        fc.len() as u32,
    ] {
        m.extend_from_slice(&x.to_le_bytes());
    }
    m.extend_from_slice(&fc);
    m.resize(HEADER_SIZE + 280, 0);
    let e = event_to_host(&m).unwrap();
    assert_eq!(
        (e.port_type, e.cmd),
        (port_type::OUTPUT, event::FORMAT_CHANGED)
    );
    let c = format_changed(&e.data).unwrap();
    assert_eq!((c.buffer_num_recommended, c.format.video.width), (4, 1280));
    assert_eq!(c.format, f);
}
