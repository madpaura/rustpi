# Licence of vibe-hevc-rpi

SPDX-License-Identifier: GPL-2.0-or-later

This crate is **not** under vibeOS's MIT licence. It builds the command lists of the Raspberry
Pi 4's HEVC decoder block following Linux's `hevc_dec` driver
(`drivers/media/platform/raspberrypi/hevc_dec/hevc_d_h265.c`), which is:

    Copyright (C) 2020 Raspberry Pi Ltd
    Based on the Cedrus VPU driver, that is:
    Copyright (C) 2016 Florent Revest <florent.revest@free-electrons.com>
    Copyright (C) 2018 Paul Kocialkowski <paul.kocialkowski@bootlin.com>
    Copyright (C) 2018 Bootlin

and licensed under the GNU General Public License, version 2 or (at your option) any later
version. The licence's text is [LICENSE-GPL-2.0](LICENSE-GPL-2.0) (from
<https://www.gnu.org/licenses/old-licenses/gpl-2.0.txt>); the system image carries the same file
as `/licenses/GPL-2.0.txt`, next to the programs that link this crate.

What this means for vibeOS: a program that links this crate (the H.265 decoding tools and the
Video app once it plays H.265) is distributed under GPL-2.0-or-later as a whole, with its
source. The kernel does not link it (it checks and runs the lists; that code is MIT), nor do the
other crates.
