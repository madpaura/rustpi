//! The hardware video decoder (`vibe_rt::vdec`): refused without the media right, a wrong
//! handle or codec refused cleanly, and `UNSUPPORTED` on a machine without a decoder (QEMU). On a
//! board with one, a second session is `BUSY` while the first is open and free again once it
//! is closed.

use vibe_rt::abi::{VdecBuffer, VdecEvent, rights};
use vibe_rt::error::Error;
use vibe_rt::handle::AsHandle;
use vibe_rt::sys;
use vibe_rt::vdec::Decoder;

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[Test {
    name: "vdec::refusals",
    f: refusals,
}];

fn refusals() {
    let Some(res) = crate::t_polish::resource() else {
        check!(false, "init did not lend the suite a resource");
        return;
    };
    // Without MEDIA: refused, whatever the machine.
    let weak = res.duplicate(rights::BASIC | rights::NET_ADMIN).unwrap();
    check_eq!(Decoder::open(&weak).err(), Some(Error::ACCESS));
    // Not a resource, no handle.
    let timer = vibe_rt::sysinfo::Timer::create().unwrap();
    check_eq!(
        Decoder::open(timer.as_handle()).err(),
        Some(Error::WRONG_TYPE)
    );
    check_eq!(sys::vdec_open(0, 1).err(), Some(Error::BAD_HANDLE));
    let media = res.duplicate(rights::BASIC | rights::MEDIA).unwrap();
    // Another codec: none is decoded but H.264.
    check_eq!(
        sys::vdec_open(media.raw(), 7).err(),
        Some(Error::UNSUPPORTED)
    );
    // The session calls on handles that are not sessions.
    let t = timer.as_handle().raw();
    check_eq!(
        sys::vdec_feed(t, &[0, 0, 1], 0).err(),
        Some(Error::WRONG_TYPE)
    );
    let mut e = VdecEvent::default();
    check_eq!(sys::vdec_next(t, &mut e).err(), Some(Error::WRONG_TYPE));
    check_eq!(sys::vdec_release(t, 0, 1).err(), Some(Error::WRONG_TYPE));
    let mut b = VdecBuffer::default();
    check_eq!(
        sys::vdec_buffer(t, 1, 0, &mut b).err(),
        Some(Error::WRONG_TYPE)
    );
    check_eq!(sys::vdec_control(t, 1).err(), Some(Error::WRONG_TYPE));
    check_eq!(sys::vdec_next(0, &mut e).err(), Some(Error::BAD_HANDLE));
    match Decoder::open(&media) {
        Err(Error::UNSUPPORTED) => {
            vibe_rt::println!(
                "utest vdec: no hardware decoder (not an Amlogic board): checked the refusals"
            );
        }
        Ok(d) => {
            // A board: one session at a time; nothing to take yet; bad input refused.
            check_eq!(Decoder::open(&media).err(), Some(Error::BUSY));
            check_eq!(d.next().err(), Some(Error::SHOULD_WAIT));
            check_eq!(d.feed(&[], 0).err(), Some(Error::INVALID));
            check_eq!(d.feed(&[0, 0, 1, 9], u64::MAX).err(), Some(Error::INVALID));
            check_eq!(d.buffer(1, 0).err(), Some(Error::NOT_FOUND));
            check_eq!(d.release_ticket(0, 1).err(), Some(Error::BAD_STATE));
            check_eq!(sys::vdec_control(d.raw(), 9).err(), Some(Error::INVALID));
            drop(d);
            // Closed: the next open waits for the close and gets the decoder.
            check!(Decoder::open(&media).is_ok());
        }
        Err(e) => check!(false, "vdec open: {:?}", e),
    }
}
