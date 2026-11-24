//! SPICE QUIC image decoder, a port of spice-common's `quic.c` (itself based on
//! SFALIC by Roman Starosolski).
//!
//! QUIC codes each colour channel with adaptive Golomb-Rice codes: every sample
//! is predicted from its left/upper neighbours, the prediction error is mapped
//! to an unsigned value and coded with a code whose parameter is chosen by a
//! per-channel context model (buckets keyed by the previous error). Runs of
//! identical pixels are coded with a MELCODE run-length coder.

use crate::pixmap::check_dims;
use crate::{CodecError, PixelFormat, Pixmap, Result};

/// ASCII "QUIC".
const MAGIC: u32 = 0x4349_5551;
const VERSION: u32 = 0;

const TYPE_RGB16: u32 = 2;
const TYPE_RGB24: u32 = 3;
const TYPE_RGB32: u32 = 4;
const TYPE_RGBA: u32 = 5;

/// Maximum Golomb codeword length.
const MAX_CODE_LEN: u32 = 26;
/// Wait-mask index at which the model update rate stops slowing down.
const WMI_MAX: u32 = 6;
/// Number of samples coded before the wait-mask index is increased.
const WMI_NEXT: u32 = 2048;
/// `wm_trigger` per wait-mask index for model evolution 3.
const WM_TRIGGER: [u32; 11] = [110, 550, 900, 800, 550, 400, 350, 250, 140, 160, 140];

/// MELCODE run-length exponents per state.
const MELC_LEN: [u32; 32] =
    [0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 9, 10, 11, 12, 13, 14, 15];

#[rustfmt::skip]
const TABRAND: [u32; 256] = [
    0x02c57542, 0x35427717, 0x2f5a2153, 0x9244f155, 0x7bd26d07, 0x354c6052, 0x57329b28, 0x2993868e,
    0x6cd8808c, 0x147b46e0, 0x99db66af, 0xe32b4cac, 0x1b671264, 0x9d433486, 0x62a4c192, 0x06089a4b,
    0x9e3dce44, 0xdaabee13, 0x222425ea, 0xa46f331d, 0xcd589250, 0x8bb81d7f, 0xc8b736b9, 0x35948d33,
    0xd7ac7fd0, 0x5fbe2803, 0x2cfbc105, 0x013dbc4e, 0x7a37820f, 0x39f88e9e, 0xedd58794, 0xc5076689,
    0xfcada5a4, 0x64c2f46d, 0xb3ba3243, 0x8974b4f9, 0x5a05aebd, 0x20afcd00, 0x39e2b008, 0x88a18a45,
    0x600bde29, 0xf3971ace, 0xf37b0a6b, 0x7041495b, 0x70b707ab, 0x06beffbb, 0x4206051f, 0xe13c4ee3,
    0xc1a78327, 0x91aa067c, 0x8295f72a, 0x732917a6, 0x1d871b4d, 0x4048f136, 0xf1840e7e, 0x6a6048c1,
    0x696cb71a, 0x7ff501c3, 0x0fc6310b, 0x57e0f83d, 0x8cc26e74, 0x11a525a2, 0x946934c7, 0x7cd888f0,
    0x8f9d8604, 0x4f86e73b, 0x04520316, 0xdeeea20c, 0xf1def496, 0x67687288, 0xf540c5b2, 0x22401484,
    0x3478658a, 0xc2385746, 0x01979c2c, 0x5dad73c8, 0x0321f58b, 0xf0fedbee, 0x92826ddf, 0x284bec73,
    0x5b1a1975, 0x03df1e11, 0x20963e01, 0xa17cf12b, 0x740d776e, 0xa7a6bf3c, 0x01b5cce4, 0x1118aa76,
    0xfc6fac0a, 0xce927e9b, 0x00bf2567, 0x806f216c, 0xbca69056, 0x795bd3e9, 0xc9dc4557, 0x8929b6c2,
    0x789d52ec, 0x3f3fbf40, 0xb9197368, 0xa38c15b5, 0xc3b44fa8, 0xca8333b0, 0xb7e8d590, 0xbe807feb,
    0xbf5f8360, 0xd99e2f5c, 0x372928e1, 0x7c757c4c, 0x0db5b154, 0xc01ede02, 0x1fc86e78, 0x1f3985be,
    0xb4805c77, 0x00c880fa, 0x974c1b12, 0x35ab0214, 0xb2dc840d, 0x5b00ae37, 0xd313b026, 0xb260969d,
    0x7f4c8879, 0x1734c4d3, 0x49068631, 0xb9f6a021, 0x6b863e6f, 0xcee5debf, 0x29f8c9fb, 0x53dd6880,
    0x72b61223, 0x1f67a9fd, 0x0a0f6993, 0x13e59119, 0x11cca12e, 0xfe6b6766, 0x16b6effc, 0x97918fc4,
    0xc2b8a563, 0x94f2f741, 0x0bfa8c9a, 0xd1537ae8, 0xc1da349c, 0x873c60ca, 0x95005b85, 0x9b5c080e,
    0xbc8abbd9, 0xe1eab1d2, 0x6dac9070, 0x4ea9ebf1, 0xe0cf30d4, 0x1ef5bd7b, 0xd161043e, 0x5d2fa2e2,
    0xff5d3cae, 0x86ed9f87, 0x2aa1daa1, 0xbd731a34, 0x9e8f4b22, 0xb1c2c67a, 0xc21758c9, 0xa182215d,
    0xccb01948, 0x8d168df7, 0x04238cfe, 0x368c3dbc, 0x0aeadca5, 0xbad21c24, 0x0a71fee5, 0x9fc5d872,
    0x54c152c6, 0xfc329483, 0x6783384a, 0xeddb3e1c, 0x65f90e30, 0x884ad098, 0xce81675a, 0x4b372f7d,
    0x68bf9a39, 0x43445f1e, 0x40f8d8cb, 0x90d5acb6, 0x4cd07282, 0x349eeb06, 0x0c9d5332, 0x520b24ef,
    0x80020447, 0x67976491, 0x2f931ca3, 0xfe9b0535, 0xfcd30220, 0x61a9e6cc, 0xa487d8d7, 0x3f7c5dd1,
    0x7d0127c5, 0x48f51d15, 0x60dea871, 0xc9a91cb7, 0x58b53bb3, 0x9d5e0b2d, 0x624a78b4, 0x30dbee1b,
    0x9bdf22e7, 0x1df5c299, 0x2d5643a7, 0xf4dd35ff, 0x03ca8fd6, 0x53b47ed8, 0x6f2c19aa, 0xfeb0c1f4,
    0x49e54438, 0x2f2577e6, 0xbf876969, 0x72440ea9, 0xfa0bafb8, 0x74f5b3a0, 0x7dd357cd, 0x89ce1358,
    0x6ef2cdda, 0x1e7767f3, 0xa6be9fdb, 0x4f5f88f8, 0xba994a3a, 0x08ca6b65, 0xe0893818, 0x9e00a16a,
    0xf42bfc8f, 0x9972eedc, 0x749c8b51, 0x32c05f5e, 0xd706805f, 0x6bfbb7cf, 0xd9210a10, 0x31a1db97,
    0x923a9559, 0x37a7a1f6, 0x059f8861, 0xca493e62, 0x65157e81, 0x8f6467dd, 0xab85ff9f, 0x9331aff2,
    0x8616b9f5, 0xedbd5695, 0xee7e29b1, 0x313ac44f, 0xb903112f, 0x432ef649, 0xdc0a36c0, 0x61cf2bba,
    0x81474925, 0xa8b6c7ad, 0xee5931de, 0xb2f8158d, 0x59fb7409, 0x2e3dfaed, 0x9af25a3f, 0xe1fed4d5,
];

/// `n` low bits set (`n <= 32`).
const fn bitmask(n: u32) -> u32 {
    if n >= 32 { u32::MAX } else { (1 << n) - 1 }
}

const fn ceil_log2(val: u32) -> u32 {
    if val <= 1 { 0 } else { 32 - (val - 1).leading_zeros() }
}

// ---------------------------------------------------------------------------
// Code family: static tables for one sample depth (8 or 5 bits per channel).
// ---------------------------------------------------------------------------

/// Golomb code tables and context-bucket layout for one sample depth.
#[derive(Debug)]
struct Family {
    bpc: u32,
    /// Sample mask (`levels - 1`).
    mask: u32,
    /// Per code: number of plain Golomb-Rice codewords.
    n_gr_codewords: [u32; 8],
    /// Per code: length of the escape (not-GR) codeword.
    not_gr_cwlen: [u32; 8],
    /// Per code: lookahead words `<=` this start with an escape prefix.
    not_gr_prefixmask: [u32; 8],
    /// Per code: suffix length of the escape codeword.
    not_gr_suffixlen: [u32; 8],
    /// `code_len[value][code]`: codeword length, used for model updates.
    code_len: [[u8; 8]; 256],
    /// Maps a coded value back to a signed prediction error (mod `levels`).
    xlat_l2u: [u8; 256],
    /// Context value (already masked to the depth) -> bucket index.
    bucket_of: [u8; 256],
}

impl Family {
    const fn new(bpc: u32) -> Self {
        let levels = 1u32 << bpc;
        let mut f = Family {
            bpc,
            mask: levels - 1,
            n_gr_codewords: [0; 8],
            not_gr_cwlen: [0; 8],
            not_gr_prefixmask: [0; 8],
            not_gr_suffixlen: [0; 8],
            code_len: [[0; 8]; 256],
            xlat_l2u: [0; 256],
            bucket_of: [0; 256],
        };

        let mut l = 0;
        while l < bpc {
            let mut altprefixlen = MAX_CODE_LEN - bpc;
            if altprefixlen > bitmask(bpc - l) {
                altprefixlen = bitmask(bpc - l);
            }
            let altcodewords = levels - (altprefixlen << l);
            let li = l as usize;
            f.n_gr_codewords[li] = altprefixlen << l;
            f.not_gr_suffixlen[li] = ceil_log2(altcodewords);
            f.not_gr_cwlen[li] = altprefixlen + f.not_gr_suffixlen[li];
            f.not_gr_prefixmask[li] = bitmask(32 - altprefixlen);

            let mut n = 0;
            while n < 256 {
                f.code_len[n][li] = if (n as u32) < f.n_gr_codewords[li] {
                    ((n as u32 >> l) + l + 1) as u8
                } else {
                    f.not_gr_cwlen[li] as u8
                };
                n += 1;
            }
            l += 1;
        }

        let mut s = 0;
        while s < levels {
            f.xlat_l2u[s as usize] = if s & 1 != 0 { f.mask - (s >> 1) } else { s >> 1 } as u8;
            s += 1;
        }

        // Bucket sizes 1, 2, 4, 8, ... (model evolution 3); the last bucket
        // absorbs the remainder when the next one would not fit.
        let mut bucket_start = [0u32; 9];
        let mut nbuckets = 0;
        let (mut bsize, mut bend) = (1u32, 0u32);
        loop {
            let bstart = if nbuckets == 0 { 0 } else { bend + 1 };
            if nbuckets > 0 {
                bsize *= 2;
            }
            bend = bstart + bsize - 1;
            if bend + bsize >= levels {
                bend = levels - 1;
            }
            bucket_start[nbuckets] = bstart;
            nbuckets += 1;
            if bend >= levels - 1 {
                break;
            }
        }
        bucket_start[nbuckets] = levels;
        let mut v = 0;
        while v < 256 {
            let masked = v & f.mask;
            let mut b = 0;
            while masked >= bucket_start[b + 1] {
                b += 1;
            }
            f.bucket_of[v as usize] = b as u8;
            v += 1;
        }
        f
    }

    /// Decodes one Golomb codeword with code `l` from the 32-bit lookahead
    /// `bits`; returns the value (truncated to a byte, as in C) and its length.
    #[inline(always)]
    fn golomb_decode(&self, l: usize, bits: u32) -> (u8, u32) {
        let l = l & 7;
        if bits > self.not_gr_prefixmask[l] {
            let zeroprefix = bits.leading_zeros();
            let cwlen = zeroprefix + 1 + l as u32;
            let v = (zeroprefix << l) | ((bits >> (32 - cwlen)) & bitmask(l as u32));
            (v as u8, cwlen)
        } else {
            let cwlen = self.not_gr_cwlen[l];
            let v = self.n_gr_codewords[l] + ((bits >> (32 - cwlen)) & bitmask(self.not_gr_suffixlen[l]));
            (v as u8, cwlen)
        }
    }
}

static FAMILY_8BPC: Family = Family::new(8);
static FAMILY_5BPC: Family = Family::new(5);

// ---------------------------------------------------------------------------
// Bit reader
// ---------------------------------------------------------------------------

/// MSB-first reader over little-endian u32 words with a 32-bit lookahead.
///
/// Reads past the end yield zero bits; [`BitReader::check`] reports
/// `Truncated` once a consumed bit (or the lookahead the C decoder would have
/// loaded) lies beyond the input, matching where `quic.c` fails.
#[derive(Debug)]
struct BitReader<'a> {
    words: std::slice::Iter<'a, [u8; 4]>,
    /// Upcoming bits, MSB-aligned; at least 32 valid bits between calls.
    buf: u64,
    valid: u32,
    loaded_words: u64,
    /// Highest permissible number of consumed bits.
    max_consumed: u64,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Result<Self> {
        let nwords = (data.len() / 4) as u64;
        if nwords == 0 {
            return Err(CodecError::Truncated);
        }
        let mut r = BitReader {
            words: data.as_chunks::<4>().0.iter(),
            buf: 0,
            valid: 0,
            loaded_words: 0,
            max_consumed: (nwords - 1) * 32,
        };
        r.refill();
        r.refill();
        Ok(r)
    }

    #[inline(always)]
    fn refill(&mut self) {
        let w = self.words.next().map_or(0, |c| u32::from_le_bytes(*c));
        self.buf |= u64::from(w) << (32 - self.valid);
        self.valid += 32;
        self.loaded_words += 1;
    }

    /// The next 32 bits of the stream.
    #[inline(always)]
    fn peek(&self) -> u32 {
        (self.buf >> 32) as u32
    }

    /// Consumes `len` (1..=32) bits.
    #[inline(always)]
    fn eat(&mut self, len: u32) {
        self.buf <<= len;
        self.valid -= len;
        if self.valid < 32 {
            self.refill();
        }
    }

    fn read_u32(&mut self) -> u32 {
        let v = self.peek();
        self.eat(32);
        v
    }

    fn check(&self) -> Result<()> {
        let consumed = self.loaded_words * 32 - u64::from(self.valid);
        if consumed > self.max_consumed { Err(CodecError::Truncated) } else { Ok(()) }
    }
}

// ---------------------------------------------------------------------------
// Adaptive model state
// ---------------------------------------------------------------------------

/// Context bucket: accumulated code lengths per Golomb code and the best code.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    counters: [u32; 8],
    bestcode: u8,
}

/// Per-channel model: context buckets plus the previous row's coded values.
#[derive(Debug)]
struct Channel {
    buckets: [Bucket; 8],
    /// Coded values of the current row; index `i + 1` is pixel `i`, index 0 is
    /// the row's left context (C's `correlate_row[-1]`). Entries not rewritten
    /// in a row (skipped by a run) keep their stale values, as in C.
    correlate: Vec<u8>,
}

impl Channel {
    fn new(family: &Family, width: usize) -> Self {
        let bucket = Bucket { counters: [0; 8], bestcode: (family.bpc - 1) as u8 };
        Channel { buckets: [bucket; 8], correlate: vec![0; width + 1] }
    }

    #[inline(always)]
    fn bucket(&mut self, family: &Family, ctx: u8) -> &mut Bucket {
        &mut self.buckets[usize::from(family.bucket_of[usize::from(ctx)] & 7)]
    }

    /// Updates the bucket selected by context `ctx` with coded value `val`.
    #[inline]
    fn update_model(&mut self, family: &Family, wm_trigger: u32, ctx: u8, val: u8) {
        let bpc = family.bpc as usize;
        let lens = &family.code_len[usize::from(val)];
        let bucket = self.bucket(family, ctx);
        let counters = &mut bucket.counters[..bpc];

        let mut best = bpc - 1;
        counters[best] = counters[best].wrapping_add(u32::from(lens[best]));
        let mut best_len = counters[best];
        for i in (0..bpc - 1).rev() {
            counters[i] = counters[i].wrapping_add(u32::from(lens[i]));
            if counters[i] < best_len {
                best = i;
                best_len = counters[i];
            }
        }
        bucket.bestcode = best as u8;

        if best_len > wm_trigger {
            for c in counters {
                *c >>= 1;
            }
        }
    }
}

/// State shared by the channels coded together (`CommonState` in C): model
/// update pacing (wait mask) and the MELCODE run-length coder.
#[derive(Debug)]
struct CommonState {
    waitcnt: usize,
    tabrand_seed: u32,
    wm_trigger: u32,
    wmidx: u32,
    wmileft: u32,
    melcstate: usize,
    melclen: u32,
}

impl CommonState {
    fn new() -> Self {
        CommonState {
            waitcnt: 0,
            tabrand_seed: 0xff,
            wm_trigger: WM_TRIGGER[0],
            wmidx: 0,
            wmileft: WMI_NEXT,
            melcstate: 0,
            melclen: MELC_LEN[0],
        }
    }

    #[inline]
    fn tabrand(&mut self) -> u32 {
        self.tabrand_seed = self.tabrand_seed.wrapping_add(1);
        TABRAND[(self.tabrand_seed & 0xff) as usize]
    }

    fn next_wait_level(&mut self) {
        self.wmidx += 1;
        self.wm_trigger = WM_TRIGGER[(self.wmidx as usize).min(10)];
        self.wmileft = WMI_NEXT;
    }

    fn melc_up(&mut self) {
        if self.melcstate < MELC_LEN.len() - 1 {
            self.melcstate += 1;
            self.melclen = MELC_LEN[self.melcstate];
        }
    }

    /// Decodes a run length of at most `limit` pixels.
    fn decode_run(&mut self, r: &mut BitReader, limit: usize) -> Result<usize> {
        let mut run = 0usize;
        loop {
            let ones = ((r.peek() >> 24) as u8).leading_ones();
            for _ in 0..ones {
                run += 1 << self.melclen;
                self.melc_up();
            }
            if run > limit {
                return Err(CodecError::Corrupt("QUIC run length exceeds row"));
            }
            if ones != 8 {
                r.eat(ones + 1);
                break;
            }
            r.eat(8);
        }
        if self.melclen != 0 {
            run += (r.peek() >> (32 - self.melclen)) as usize;
            r.eat(self.melclen);
        }
        if self.melcstate != 0 {
            self.melcstate -= 1;
            self.melclen = MELC_LEN[self.melcstate];
        }
        if run > limit {
            return Err(CodecError::Corrupt("QUIC run length exceeds row"));
        }
        Ok(run)
    }
}

// ---------------------------------------------------------------------------
// Pixel layouts
// ---------------------------------------------------------------------------

/// A group of channels coded together, stored in `0xAARRGGBB` output pixels.
trait Layout {
    /// Bit offset of each channel in the output pixel, in coding order.
    const SHIFTS: &'static [u32];
    /// Output pixel bits owned by this group.
    const MASK: u32;
    /// Samples are 5-bit (RGB16) and stored expanded to 8 bits.
    const BPC5: bool;

    fn family() -> &'static Family {
        if Self::BPC5 { &FAMILY_5BPC } else { &FAMILY_8BPC }
    }

    /// Sample value of the channel at `shift` in output pixel `px`.
    #[inline(always)]
    fn get(px: u32, shift: u32) -> u32 {
        let byte = (px >> shift) & 0xff;
        if Self::BPC5 { byte >> 3 } else { byte }
    }

    /// Output byte for a sample (5-bit samples are expanded like C's RGB16->RGB32 path).
    #[inline(always)]
    fn put(sample: u32) -> u32 {
        if Self::BPC5 { ((sample << 3) | ((sample & 0x1f) >> 2)) & 0xff } else { sample }
    }

    #[inline(always)]
    fn same(a: u32, b: u32) -> bool {
        (a ^ b) & Self::MASK == 0
    }
}

/// RGB24/RGB32: three 8-bit channels.
struct Rgb8;
/// RGB16 (x1r5g5b5): three 5-bit channels.
struct Rgb5;
/// Alpha plane of RGBA images.
struct Alpha;

impl Layout for Rgb8 {
    const SHIFTS: &'static [u32] = &[16, 8, 0];
    const MASK: u32 = 0x00ff_ffff;
    const BPC5: bool = false;
}
impl Layout for Rgb5 {
    const SHIFTS: &'static [u32] = &[16, 8, 0];
    const MASK: u32 = 0x00ff_ffff;
    const BPC5: bool = true;
}
impl Layout for Alpha {
    const SHIFTS: &'static [u32] = &[24];
    const MASK: u32 = 0xff00_0000;
    const BPC5: bool = false;
}

// ---------------------------------------------------------------------------
// Row decoding
// ---------------------------------------------------------------------------

/// Model for one channel group, generic over its pixel layout.
#[derive(Debug)]
struct Model<L> {
    state: CommonState,
    channels: Vec<Channel>,
    _layout: std::marker::PhantomData<L>,
}

impl<L: Layout> Model<L> {
    fn new(width: usize) -> Self {
        Model {
            state: CommonState::new(),
            channels: L::SHIFTS.iter().map(|_| Channel::new(L::family(), width)).collect(),
            _layout: std::marker::PhantomData,
        }
    }

    /// Decodes pixel `i`'s channels; `predict(shift)` gives each channel's
    /// prediction. Returns the group's output bits.
    #[inline(always)]
    fn decode_px(&mut self, r: &mut BitReader, i: usize, predict: impl Fn(u32) -> u32) -> u32 {
        let family = L::family();
        let mut px = 0;
        for (ch, &shift) in self.channels.iter_mut().zip(L::SHIFTS) {
            let ctx = ch.correlate[i];
            let code = ch.bucket(family, ctx).bestcode;
            let (v, len) = family.golomb_decode(usize::from(code), r.peek());
            r.eat(len);
            ch.correlate[i + 1] = v;
            let sample = (u32::from(family.xlat_l2u[usize::from(v)]) + predict(shift)) & family.mask;
            px |= L::put(sample) << shift;
        }
        px
    }

    /// Updates every channel's model with the value coded at pixel `i`.
    #[inline]
    fn update_model(&mut self, i: usize) {
        let family = L::family();
        let trigger = self.state.wm_trigger;
        for ch in &mut self.channels {
            let (ctx, val) = (ch.correlate[i], ch.correlate[i + 1]);
            ch.update_model(family, trigger, ctx, val);
        }
    }

    /// Model update bookkeeping for the first pixel of a row.
    fn first_pixel_wait(&mut self, waitmask: u32) {
        if self.state.waitcnt != 0 {
            self.state.waitcnt -= 1;
        } else {
            self.state.waitcnt = (self.state.tabrand() & waitmask) as usize;
            self.update_model(0);
        }
    }

    /// Decodes one row. `prev` is `None` for the first row.
    fn decode_row(&mut self, r: &mut BitReader, prev: Option<&[u32]>, cur: &mut [u32]) -> Result<()> {
        for ch in &mut self.channels {
            ch.correlate[0] = if prev.is_some() { ch.correlate[1] } else { 0 };
        }
        // Split the row into segments at wait-mask level changes.
        let mut pos = 0usize;
        let mut width = cur.len() as u32;
        while self.state.wmidx < WMI_MAX && self.state.wmileft <= width {
            if self.state.wmileft != 0 {
                let end = pos + self.state.wmileft as usize;
                self.decode_seg(r, prev, cur, pos, end)?;
                width -= self.state.wmileft;
                pos = end;
            }
            self.state.next_wait_level();
        }
        if width != 0 {
            self.decode_seg(r, prev, cur, pos, pos + width as usize)?;
            if self.state.wmidx < WMI_MAX {
                self.state.wmileft -= width;
            }
        }
        Ok(())
    }

    fn decode_seg(
        &mut self,
        r: &mut BitReader,
        prev: Option<&[u32]>,
        cur: &mut [u32],
        i: usize,
        end: usize,
    ) -> Result<()> {
        match prev {
            None => {
                self.decode_seg0(r, cur, i, end);
                Ok(())
            }
            Some(prev) => self.decode_seg_n(r, prev, cur, i, end),
        }
    }

    #[inline(always)]
    fn store(cur: &mut [u32], i: usize, bits: u32) {
        cur[i] = (cur[i] & !L::MASK) | bits;
    }

    /// First-row segment: predict from the left neighbour only, no runs.
    fn decode_seg0(&mut self, r: &mut BitReader, cur: &mut [u32], mut i: usize, end: usize) {
        let waitmask = bitmask(self.state.wmidx);
        let mut stopidx;
        if i == 0 {
            let px = self.decode_px(r, 0, |_| 0);
            Self::store(cur, 0, px);
            self.first_pixel_wait(waitmask);
            i = 1;
        }
        stopidx = i + self.state.waitcnt;

        let mut decode_one = |m: &mut Self, r: &mut BitReader, i: usize| {
            let left = cur[i - 1];
            let px = m.decode_px(r, i, |sh| L::get(left, sh));
            Self::store(cur, i, px);
        };
        while stopidx < end {
            while i <= stopidx {
                decode_one(self, r, i);
                i += 1;
            }
            self.update_model(stopidx);
            stopidx = i + (self.state.tabrand() & waitmask) as usize;
        }
        while i < end {
            decode_one(self, r, i);
            i += 1;
        }
        self.state.waitcnt = stopidx - end;
    }

    /// Later-row segment: predict from the mean of left and upper neighbours,
    /// with MELCODE runs where both rows suggest a flat area.
    fn decode_seg_n(
        &mut self,
        r: &mut BitReader,
        prev: &[u32],
        cur: &mut [u32],
        mut i: usize,
        end: usize,
    ) -> Result<()> {
        let waitmask = bitmask(self.state.wmidx);
        let mut run_index = 0usize;
        let mut stopidx;
        if i == 0 {
            let up = prev[0];
            let px = self.decode_px(r, 0, |sh| L::get(up, sh));
            Self::store(cur, 0, px);
            self.first_pixel_wait(waitmask);
            i = 1;
        }
        stopidx = i + self.state.waitcnt;

        // Decodes pixel `i` unless a run is predicted there (returns false).
        let decode_one = |m: &mut Self, r: &mut BitReader, cur: &mut [u32], i: usize, run_index| {
            if L::same(prev[i - 1], prev[i]) && run_index != i && i > 2 && L::same(cur[i - 1], cur[i - 2]) {
                return false;
            }
            let (left, up) = (cur[i - 1], prev[i]);
            let px = m.decode_px(r, i, |sh| (L::get(left, sh) + L::get(up, sh)) >> 1);
            Self::store(cur, i, px);
            true
        };

        loop {
            'run: {
                while stopidx < end {
                    while i <= stopidx {
                        if !decode_one(self, r, cur, i, run_index) {
                            break 'run;
                        }
                        i += 1;
                    }
                    self.update_model(stopidx);
                    stopidx = i + (self.state.tabrand() & waitmask) as usize;
                }
                while i < end {
                    if !decode_one(self, r, cur, i, run_index) {
                        break 'run;
                    }
                    i += 1;
                }
                self.state.waitcnt = stopidx - end;
                return Ok(());
            }

            // Run of pixels equal to their left neighbour.
            self.state.waitcnt = stopidx - i;
            run_index = i;
            let run = self.state.decode_run(r, end - i)?;
            for j in i..i + run {
                let bits = cur[j - 1] & L::MASK;
                Self::store(cur, j, bits);
            }
            i += run;
            if i == end {
                return Ok(());
            }
            stopidx = i + self.state.waitcnt;
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Decodes a QUIC-compressed image. `data` is the raw `BinaryData` payload.
///
/// RGB16/RGB24/RGB32 images decode to [`PixelFormat::Xrgb32`] (alpha byte 0),
/// RGBA to [`PixelFormat::Argb32`]. Grayscale is not used by SPICE servers for
/// display and is rejected.
pub fn decode_quic(data: &[u8]) -> Result<Pixmap> {
    let mut r = BitReader::new(data)?;
    let magic = r.read_u32();
    if magic != MAGIC {
        return Err(CodecError::BadMagic(magic));
    }
    let version = r.read_u32();
    if version != VERSION {
        return Err(CodecError::BadVersion(version));
    }
    let ty = r.read_u32();
    let width = r.read_u32();
    let height = r.read_u32();
    r.check()?;
    check_dims(width, height)?;

    let format = match ty {
        TYPE_RGB16 | TYPE_RGB24 | TYPE_RGB32 => PixelFormat::Xrgb32,
        TYPE_RGBA => PixelFormat::Argb32,
        _ => return Err(CodecError::UnsupportedType(ty)),
    };
    let mut pixmap = Pixmap::checked_new(width, height, format)?;
    let w = width as usize;
    match ty {
        TYPE_RGB16 => decode_rows::<Rgb5>(&mut r, &mut pixmap.data, w, false)?,
        TYPE_RGBA => decode_rows::<Rgb8>(&mut r, &mut pixmap.data, w, true)?,
        _ => decode_rows::<Rgb8>(&mut r, &mut pixmap.data, w, false)?,
    }
    Ok(pixmap)
}

/// Decodes all rows into `data`; with `alpha`, each row's RGB is followed by
/// its alpha plane.
fn decode_rows<L: Layout>(r: &mut BitReader, data: &mut [u32], w: usize, alpha: bool) -> Result<()> {
    let mut rgb = Model::<L>::new(w);
    let mut a = alpha.then(|| Model::<Alpha>::new(w));
    for y in 0..data.len() / w {
        let (done, rest) = data.split_at_mut(y * w);
        let prev = y.checked_sub(1).map(|_| &done[done.len() - w..]);
        let cur = &mut rest[..w];
        rgb.decode_row(r, prev, cur)?;
        if let Some(a) = &mut a {
            a.decode_row(r, prev, cur)?;
        }
        r.check()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(ty: u32, w: u32, h: u32) -> Vec<u8> {
        [MAGIC, VERSION, ty, w, h].iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// Minimal MSB-first bit writer producing QUIC-style LE words.
    struct BitWriter {
        out: Vec<u32>,
        acc: u64,
        n: u32,
    }

    impl BitWriter {
        fn new() -> Self {
            BitWriter { out: vec![], acc: 0, n: 0 }
        }
        fn put(&mut self, v: u32, len: u32) {
            self.acc = (self.acc << len) | u64::from(v);
            self.n += len;
            while self.n >= 32 {
                self.n -= 32;
                self.out.push((self.acc >> self.n) as u32);
            }
        }
        fn finish(mut self) -> Vec<u8> {
            if self.n > 0 {
                let n = 32 - self.n;
                self.put(0, n);
            }
            self.put(0, 32);
            self.out.iter().flat_map(|w| w.to_le_bytes()).collect()
        }
    }

    #[test]
    fn family_tables() {
        let f = &FAMILY_8BPC;
        assert_eq!(f.n_gr_codewords, [18, 36, 72, 144, 240, 224, 192, 128]);
        assert_eq!(f.not_gr_cwlen[0], 26);
        assert_eq!(f.bucket_of[0], 0);
        assert_eq!(f.bucket_of[2], 1);
        assert_eq!(f.bucket_of[127], 7);
        assert_eq!(f.bucket_of[255], 7);
        let f = &FAMILY_5BPC;
        assert_eq!(f.n_gr_codewords[..5], [21, 30, 28, 24, 16]);
        assert_eq!(f.bucket_of[15], 4);
        assert_eq!(f.bucket_of[31], 4);
        assert_eq!(f.bucket_of[32], 0);
        assert_eq!(f.xlat_l2u[1], 31);
        assert_eq!(f.xlat_l2u[32], 0);
    }

    #[test]
    fn single_pixel_rgb32() {
        // 1x1: each channel (r, g, b) uses the initial code 7, whose codeword
        // for v < 128 is a 1 bit followed by v in 7 bits.
        let mut w = BitWriter::new();
        for v in [0x10, 0x20, 0x30] {
            w.put(0b1, 1);
            w.put(v, 7);
        }
        let mut data = header(TYPE_RGB32, 1, 1);
        data.extend(w.finish());
        let p = decode_quic(&data).unwrap();
        assert_eq!(p.format, PixelFormat::Xrgb32);
        // xlat_l2u: even v -> v / 2.
        assert_eq!(p.data, vec![0x0008_1018]);
    }

    #[test]
    fn rejects_bad_headers() {
        assert!(matches!(decode_quic(&[]), Err(CodecError::Truncated)));
        assert!(matches!(decode_quic(&[1, 2, 3]), Err(CodecError::Truncated)));
        let mut d = header(TYPE_RGB32, 4, 4);
        d[0] ^= 1;
        assert!(matches!(decode_quic(&d), Err(CodecError::BadMagic(_))));
        let mut d = header(TYPE_RGB32, 4, 4);
        d[4] = 1;
        assert!(matches!(decode_quic(&d), Err(CodecError::BadVersion(1))));
        let mut d = header(1, 4, 4);
        d.extend([0; 64]);
        assert!(matches!(decode_quic(&d), Err(CodecError::UnsupportedType(1))));
        let mut d = header(TYPE_RGB32, 0, 4);
        d.extend([0; 64]);
        assert!(matches!(decode_quic(&d), Err(CodecError::BadDimensions { .. })));
        let mut d = header(TYPE_RGB32, 0x8000_0000, 4);
        d.extend([0; 64]);
        assert!(matches!(decode_quic(&d), Err(CodecError::BadDimensions { .. })));
        // Header complete but no lookahead word: C fails here too.
        assert!(matches!(decode_quic(&header(TYPE_RGB32, 1, 1)), Err(CodecError::Truncated)));
    }

    /// Small xorshift PRNG for deterministic garbage.
    fn rng(seed: u64) -> impl FnMut() -> u64 {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    /// A real encoder output (from the C reference) with runs and an alpha plane.
    const REAL_STREAM: &[u8] = include_bytes!("../tests/fixtures/quic/rgba_gradient_65x7.quic");

    #[test]
    fn truncation_never_panics() {
        assert!(decode_quic(REAL_STREAM).is_ok());
        // Every cut loses at least the final (lookahead) word, which C requires.
        for cut in 0..REAL_STREAM.len() {
            assert!(decode_quic(&REAL_STREAM[..cut]).is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn bitflips_never_panic() {
        let mut next = rng(7);
        for _ in 0..3000 {
            let mut d = REAL_STREAM.to_vec();
            for _ in 0..1 + next() % 3 {
                // Leave the 20-byte header intact so the body decoder runs.
                let bit = 160 + (next() % (d.len() as u64 * 8 - 160)) as usize;
                d[bit / 8] ^= 1 << (bit % 8);
            }
            let _ = decode_quic(&d);
        }
    }

    #[test]
    fn truncated_payload_is_error() {
        // All-zero payload decodes as escape codes and consumes bits steadily,
        // so a short one must run out.
        for ty in [TYPE_RGB16, TYPE_RGB32, TYPE_RGBA] {
            let mut d = header(ty, 64, 64);
            d.extend([0u8; 32]);
            assert!(matches!(decode_quic(&d), Err(CodecError::Truncated)), "type {ty}");
        }
    }

    #[test]
    fn garbage_never_panics() {
        let mut next = rng(42);
        for iter in 0..2000u64 {
            let len = (next() % 600) as usize;
            let mut d: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if iter % 2 == 0 {
                // Keep a plausible header so the body decoder is exercised.
                let ty = 2 + (next() % 4) as u32;
                let w = 1 + (next() % 70) as u32;
                let h = 1 + (next() % 20) as u32;
                let mut hd = header(ty, w, h);
                hd.extend(d);
                d = hd;
            }
            let _ = decode_quic(&d);
        }
    }

    #[test]
    fn all_ones_runs_are_bounded() {
        // Long streams of 1 bits drive the run decoder toward huge lengths.
        for ty in [TYPE_RGB16, TYPE_RGB32, TYPE_RGBA] {
            let mut d = header(ty, 300, 300);
            d.extend(std::iter::repeat_n(0xffu8, 40_000));
            assert!(decode_quic(&d).is_err());
        }
    }
}
