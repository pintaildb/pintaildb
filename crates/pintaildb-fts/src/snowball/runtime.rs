//! The Snowball runtime (`runtime/utilities.c` and `runtime/api.c` of the extension's libstemmer), in safe Rust.
//!
//! The stemmers in this folder are translated from the C that Snowball generated for the extension, and call these
//! functions with the arguments the C passes: positions are `i32` byte offsets into `SnEnv::p`, and a string
//! argument comes with its size. The buffer `p` holds exactly the current word, so `p.len()` is the C `SIZE(p)`.

/// `struct SN_env`: the word being stemmed and the cursor, limits and slice of the algorithm.
#[derive(Debug, Default)]
pub struct SnEnv {
    pub p: Vec<u8>,
    pub c: i32,
    pub l: i32,
    pub lb: i32,
    pub bra: i32,
    pub ket: i32,
    /// The routine index `find_among` hands to the among function.
    pub af: i32,
}

/// The state of a stemmer: the environment and the stemmer's own variables.
pub trait HasEnv {
    fn env(&mut self) -> &mut SnEnv;
}

/// `struct among`: one string of an among table.
pub struct Among {
    pub s: &'static [u8],
    /// Delta of the index of the longest entry that is a substring of this one, or 0 if none.
    pub substring_i: i32,
    pub result: i32,
    /// The routine to call when this string matches (an index the among function dispatches on), or 0.
    pub function: i32,
}

impl SnEnv {
    /// `SN_set_current`: the word to stem, the cursor at its start.
    pub fn set_current(&mut self, word: &[u8]) {
        self.p.clear();
        self.p.extend_from_slice(word);
        self.l = word.len() as i32;
        self.c = 0;
        self.lb = 0;
        self.bra = 0;
        self.ket = 0;
    }
}

fn at(p: &[u8], i: i32) -> i32 {
    i32::from(p[i as usize])
}

/// `skip_utf8`: the position `n` characters forward of `c`, or -1.
pub fn skip_utf8(p: &[u8], mut c: i32, limit: i32, mut n: i32) -> i32 {
    if n < 0 {
        return -1;
    }
    while n > 0 {
        if c >= limit {
            return -1;
        }
        let b = at(p, c);
        c += 1;
        if b >= 0xC0 {
            while c < limit {
                let b = at(p, c);
                if b >= 0xC0 || b < 0x80 {
                    break;
                }
                c += 1;
            }
        }
        n -= 1;
    }
    c
}

/// `skip_b_utf8`: the position `n` characters back from `c`, or -1.
pub fn skip_b_utf8(p: &[u8], mut c: i32, limit: i32, mut n: i32) -> i32 {
    if n < 0 {
        return -1;
    }
    while n > 0 {
        if c <= limit {
            return -1;
        }
        c -= 1;
        let b = at(p, c);
        if b >= 0x80 {
            while c > limit {
                let b = at(p, c);
                if b >= 0xC0 {
                    break;
                }
                c -= 1;
            }
        }
        n -= 1;
    }
    c
}

/// `get_utf8`: the width of the character at `c` (0 at the limit) and its code point.
fn get_utf8(p: &[u8], mut c: i32, l: i32) -> (i32, i32) {
    if c >= l {
        return (0, 0);
    }
    let b0 = at(p, c);
    c += 1;
    if b0 < 0xC0 || c == l {
        return (1, b0);
    }
    let b1 = at(p, c) & 0x3F;
    c += 1;
    if b0 < 0xE0 || c == l {
        return (2, (b0 & 0x1F) << 6 | b1);
    }
    let b2 = at(p, c) & 0x3F;
    c += 1;
    if b0 < 0xF0 || c == l {
        return (3, (b0 & 0xF) << 12 | b1 << 6 | b2);
    }
    (4, (b0 & 0x7) << 18 | b1 << 12 | b2 << 6 | (at(p, c) & 0x3F))
}

/// `get_b_utf8`: the width of the character before `c` (0 at the limit) and its code point.
fn get_b_utf8(p: &[u8], mut c: i32, lb: i32) -> (i32, i32) {
    if c <= lb {
        return (0, 0);
    }
    c -= 1;
    let mut b = at(p, c);
    if b < 0x80 || c == lb {
        return (1, b);
    }
    let mut a = b & 0x3F;
    c -= 1;
    b = at(p, c);
    if b >= 0xC0 || c == lb {
        return (2, (b & 0x1F) << 6 | a);
    }
    a |= (b & 0x3F) << 6;
    c -= 1;
    b = at(p, c);
    if b >= 0xE0 || c == lb {
        return (3, (b & 0xF) << 12 | a);
    }
    c -= 1;
    (4, (at(p, c) & 0x7) << 18 | (b & 0x3F) << 12 | a)
}

/// Whether `ch` is outside the grouping `s` of the code points `min..=max`.
fn not_in(s: &[u8], min: i32, max: i32, ch: i32) -> bool {
    let ch = ch - min;
    ch + min > max || ch < 0 || (i32::from(s[(ch >> 3) as usize]) & (1 << (ch & 7))) == 0
}

pub fn in_grouping_u(z: &mut SnEnv, s: &[u8], min: i32, max: i32, repeat: i32) -> i32 {
    loop {
        let (w, ch) = get_utf8(&z.p, z.c, z.l);
        if w == 0 {
            return -1;
        }
        if not_in(s, min, max, ch) {
            return w;
        }
        z.c += w;
        if repeat == 0 {
            return 0;
        }
    }
}

pub fn in_grouping_b_u(z: &mut SnEnv, s: &[u8], min: i32, max: i32, repeat: i32) -> i32 {
    loop {
        let (w, ch) = get_b_utf8(&z.p, z.c, z.lb);
        if w == 0 {
            return -1;
        }
        if not_in(s, min, max, ch) {
            return w;
        }
        z.c -= w;
        if repeat == 0 {
            return 0;
        }
    }
}

pub fn out_grouping_u(z: &mut SnEnv, s: &[u8], min: i32, max: i32, repeat: i32) -> i32 {
    loop {
        let (w, ch) = get_utf8(&z.p, z.c, z.l);
        if w == 0 {
            return -1;
        }
        if !not_in(s, min, max, ch) {
            return w;
        }
        z.c += w;
        if repeat == 0 {
            return 0;
        }
    }
}

pub fn out_grouping_b_u(z: &mut SnEnv, s: &[u8], min: i32, max: i32, repeat: i32) -> i32 {
    loop {
        let (w, ch) = get_b_utf8(&z.p, z.c, z.lb);
        if w == 0 {
            return -1;
        }
        if !not_in(s, min, max, ch) {
            return w;
        }
        z.c -= w;
        if repeat == 0 {
            return 0;
        }
    }
}

pub fn eq_s(z: &mut SnEnv, s_size: i32, s: &[u8]) -> i32 {
    if z.l - z.c < s_size || z.p[z.c as usize..(z.c + s_size) as usize] != s[..s_size as usize] {
        return 0;
    }
    z.c += s_size;
    1
}

pub fn eq_s_b(z: &mut SnEnv, s_size: i32, s: &[u8]) -> i32 {
    if z.c - z.lb < s_size || z.p[(z.c - s_size) as usize..z.c as usize] != s[..s_size as usize] {
        return 0;
    }
    z.c -= s_size;
    1
}

/// The first byte at `i` of the string `s`, as the C reads `q[i] - w->s[i2]`.
fn diff_at(p: &[u8], i: i32, s: &[u8], i2: i32) -> i32 {
    at(p, i) - i32::from(s[i2 as usize])
}

/// `find_among`: the result of the longest string of `v` at the cursor whose routine (if any) holds, or 0.
pub fn find_among<T: HasEnv>(z: &mut T, v: &[Among], v_size: i32, call: Option<fn(&mut T) -> i32>) -> i32 {
    let (c, l) = (z.env().c, z.env().l);
    let mut i = 0;
    let mut j = v_size;
    let mut common_i = 0;
    let mut common_j = 0;
    let mut first_key_inspected = false;
    loop {
        let k = i + ((j - i) >> 1);
        let mut diff = 0;
        let mut common = common_i.min(common_j);
        let w = &v[k as usize];
        let mut i2 = common;
        while i2 < w.s.len() as i32 {
            if c + common == l {
                diff = -1;
                break;
            }
            diff = diff_at(&z.env().p, c + common, w.s, i2);
            if diff != 0 {
                break;
            }
            common += 1;
            i2 += 1;
        }
        if diff < 0 {
            j = k;
            common_j = common;
        } else {
            i = k;
            common_i = common;
        }
        if j - i <= 1 {
            if i > 0 || j == i || first_key_inspected {
                break;
            }
            first_key_inspected = true;
        }
    }
    let mut w = i;
    loop {
        let entry = &v[w as usize];
        let size = entry.s.len() as i32;
        if common_i >= size {
            z.env().c = c + size;
            if entry.function == 0 {
                return entry.result;
            }
            z.env().af = entry.function;
            let call = call.expect("an among with routines has an among function");
            if call(z) != 0 {
                z.env().c = c + size;
                return entry.result;
            }
        }
        if entry.substring_i == 0 {
            return 0;
        }
        w += entry.substring_i;
    }
}

/// `find_among_b`: `find_among` backwards from the cursor.
pub fn find_among_b<T: HasEnv>(z: &mut T, v: &[Among], v_size: i32, call: Option<fn(&mut T) -> i32>) -> i32 {
    let (c, lb) = (z.env().c, z.env().lb);
    let mut i = 0;
    let mut j = v_size;
    let mut common_i = 0;
    let mut common_j = 0;
    let mut first_key_inspected = false;
    loop {
        let k = i + ((j - i) >> 1);
        let mut diff = 0;
        let mut common = common_i.min(common_j);
        let w = &v[k as usize];
        let mut i2 = w.s.len() as i32 - 1 - common;
        while i2 >= 0 {
            if c - common == lb {
                diff = -1;
                break;
            }
            diff = diff_at(&z.env().p, c - 1 - common, w.s, i2);
            if diff != 0 {
                break;
            }
            common += 1;
            i2 -= 1;
        }
        if diff < 0 {
            j = k;
            common_j = common;
        } else {
            i = k;
            common_i = common;
        }
        if j - i <= 1 {
            if i > 0 || j == i || first_key_inspected {
                break;
            }
            first_key_inspected = true;
        }
    }
    let mut w = i;
    loop {
        let entry = &v[w as usize];
        let size = entry.s.len() as i32;
        if common_i >= size {
            z.env().c = c - size;
            if entry.function == 0 {
                return entry.result;
            }
            z.env().af = entry.function;
            let call = call.expect("an among with routines has an among function");
            if call(z) != 0 {
                z.env().c = c - size;
                return entry.result;
            }
        }
        if entry.substring_i == 0 {
            return 0;
        }
        w += entry.substring_i;
    }
}

/// `replace_s`: the bytes `c_bra..c_ket` replaced by `s`, the limit and cursor moved to match.
pub fn replace_s(z: &mut SnEnv, c_bra: i32, c_ket: i32, s_size: i32, s: &[u8]) -> i32 {
    let adjustment = s_size - (c_ket - c_bra);
    z.p.splice(c_bra as usize..c_ket as usize, s[..s_size as usize].iter().copied());
    if adjustment != 0 {
        z.l += adjustment;
        if z.c >= c_ket {
            z.c += adjustment;
        } else if z.c > c_bra {
            z.c = c_bra;
        }
    }
    0
}

fn slice_check(z: &SnEnv) -> i32 {
    if z.bra < 0 || z.bra > z.ket || z.ket > z.l || z.l > z.p.len() as i32 {
        return -1;
    }
    0
}

pub fn slice_from_s(z: &mut SnEnv, s_size: i32, s: &[u8]) -> i32 {
    if slice_check(z) < 0 {
        return -1;
    }
    replace_s(z, z.bra, z.ket, s_size, s);
    z.ket = z.bra + s_size;
    0
}

pub fn slice_del(z: &mut SnEnv) -> i32 {
    if slice_check(z) < 0 {
        return -1;
    }
    let slice_size = z.ket - z.bra;
    if slice_size != 0 {
        z.p.drain(z.bra as usize..z.ket as usize);
        z.l -= slice_size;
        if z.c >= z.ket {
            z.c -= slice_size;
        } else if z.c > z.bra {
            z.c = z.bra;
        }
        z.ket = z.bra;
    }
    0
}

pub fn insert_s(z: &mut SnEnv, bra: i32, ket: i32, s_size: i32, s: &[u8]) -> i32 {
    replace_s(z, bra, ket, s_size, s);
    if bra <= z.ket {
        let adjustment = s_size - (ket - bra);
        z.ket += adjustment;
        if bra <= z.bra {
            z.bra += adjustment;
        }
    }
    0
}

/// `slice_to`: the slice copied into `p`.
pub fn slice_to(z: &mut SnEnv, p: &mut Vec<u8>) -> i32 {
    if slice_check(z) < 0 {
        return -1;
    }
    p.clear();
    p.extend_from_slice(&z.p[z.bra as usize..z.ket as usize]);
    0
}

/// `len_utf8`: the number of characters of `p`.
pub fn len_utf8(p: &[u8]) -> i32 {
    p.iter().filter(|&&b| b >= 0xC0 || b < 0x80).count() as i32
}
