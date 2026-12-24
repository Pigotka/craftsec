//! The parts of HEVC syntax that DXVA needs from us: SPS, PPS and the start of
//! each slice header, plus picture order and reference bookkeeping.
//! Covers Main profile 4:2:0 8-bit without scaling lists, which is what our
//! encoder produces.

use anyhow::{bail, ensure, Context, Result};

pub struct Bits {
    d: Vec<u8>,
    pub pos: usize,
}

impl Bits {
    /// Takes a NAL unit and strips its header and emulation-prevention bytes.
    pub fn new(nal: &[u8]) -> Bits {
        let mut d = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &b in nal.get(2..).unwrap_or(&[]) {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            d.push(b);
        }
        Bits { d, pos: 0 }
    }
    pub fn u(&mut self, n: u32) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let b = *self.d.get(self.pos / 8).context("truncated HEVC header")?;
            v = v << 1 | (b >> (7 - self.pos % 8) & 1) as u32;
            self.pos += 1;
        }
        Ok(v)
    }
    pub fn flag(&mut self) -> Result<bool> {
        Ok(self.u(1)? != 0)
    }
    pub fn ue(&mut self) -> Result<u32> {
        let mut z = 0;
        while !self.flag()? {
            z += 1;
            ensure!(z < 32, "bad Exp-Golomb code");
        }
        Ok(((1u64 << z) - 1) as u32 + self.u(z)?)
    }
    pub fn se(&mut self) -> Result<i32> {
        let k = self.ue()? as i64;
        Ok(if k & 1 == 1 { (k + 1) / 2 } else { -k / 2 } as i32)
    }
}

/// Short-term reference picture set: (delta POC, used by current picture).
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Rps {
    pub neg: Vec<(i32, bool)>,
    pub pos: Vec<(i32, bool)>,
}

fn parse_rps(b: &mut Bits, idx: usize, sets: &[Rps], in_slice: bool) -> Result<(Rps, u8)> {
    if idx > 0 && b.flag()? {
        let delta_idx = if in_slice { b.ue()? as usize + 1 } else { 1 };
        ensure!(delta_idx <= idx, "bad reference set");
        let r = &sets[idx - delta_idx];
        let sign = b.u(1)? as i32;
        let delta = (1 - 2 * sign) * (b.ue()? as i32 + 1);
        let n = r.neg.len() + r.pos.len();
        let (mut used, mut keep) = (vec![false; n + 1], vec![true; n + 1]);
        for j in 0..=n {
            used[j] = b.flag()?;
            if !used[j] {
                keep[j] = b.flag()?;
            }
        }
        let (nn, mut o) = (r.neg.len(), Rps::default());
        // Spec equations 7-61 and 7-62.
        for i in (0..r.pos.len()).rev() {
            let d = r.pos[i].0 + delta;
            if d < 0 && keep[nn + i] {
                o.neg.push((d, used[nn + i]));
            }
        }
        if delta < 0 && keep[n] {
            o.neg.push((delta, used[n]));
        }
        for i in 0..nn {
            let d = r.neg[i].0 + delta;
            if d < 0 && keep[i] {
                o.neg.push((d, used[i]));
            }
        }
        for i in (0..nn).rev() {
            let d = r.neg[i].0 + delta;
            if d > 0 && keep[i] {
                o.pos.push((d, used[i]));
            }
        }
        if delta > 0 && keep[n] {
            o.pos.push((delta, used[n]));
        }
        for i in 0..r.pos.len() {
            let d = r.pos[i].0 + delta;
            if d > 0 && keep[nn + i] {
                o.pos.push((d, used[nn + i]));
            }
        }
        return Ok((o, n as u8));
    }
    let (n, p) = (b.ue()?, b.ue()?);
    ensure!(n <= 16 && p <= 16, "bad reference set");
    let mut o = Rps::default();
    let mut d = 0;
    for _ in 0..n {
        d -= b.ue()? as i32 + 1;
        o.neg.push((d, b.flag()?));
    }
    d = 0;
    for _ in 0..p {
        d += b.ue()? as i32 + 1;
        o.pos.push((d, b.flag()?));
    }
    Ok((o, 0))
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Sps {
    pub id: u32,
    pub chroma: u32,
    pub width: u32,
    pub height: u32,
    /// Visible size after the conformance window (which we require at 0,0).
    pub crop_w: u32,
    pub crop_h: u32,
    pub log2_poc_lsb: u32,
    pub max_dec_minus1: u32,
    pub log2_min_cb_m3: u32,
    pub log2_diff_cb: u32,
    pub log2_min_tb_m2: u32,
    pub log2_diff_tb: u32,
    pub depth_inter: u32,
    pub depth_intra: u32,
    pub amp: bool,
    pub sao: bool,
    pub pcm: bool,
    pub pcm_luma_m1: u32,
    pub pcm_chroma_m1: u32,
    pub pcm_log2_min_m3: u32,
    pub pcm_log2_diff: u32,
    pub pcm_no_filter: bool,
    pub rps: Vec<Rps>,
    pub long_term: bool,
    pub num_lt_sps: u32,
    pub temporal_mvp: bool,
    pub strong_intra: bool,
}

pub fn parse_sps(nal: &[u8]) -> Result<Sps> {
    let b = &mut Bits::new(nal);
    let mut s = Sps::default();
    b.u(4)?;
    let sub = b.u(3)?;
    b.u(1)?;
    // profile_tier_level
    b.pos += 88;
    b.u(8)?;
    let mut present = vec![];
    for _ in 0..sub {
        present.push((b.flag()?, b.flag()?));
    }
    if sub > 0 {
        b.pos += 2 * (8 - sub as usize);
    }
    for (p, l) in present {
        b.pos += if p { 88 } else { 0 } + if l { 8 } else { 0 };
    }
    s.id = b.ue()?;
    s.chroma = b.ue()?;
    ensure!(s.chroma == 1, "only 4:2:0 video is supported");
    s.width = b.ue()?;
    s.height = b.ue()?;
    (s.crop_w, s.crop_h) = (s.width, s.height);
    if b.flag()? {
        let (l, r, t, bt) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
        ensure!(l == 0 && t == 0, "unsupported crop");
        s.crop_w = s.width.checked_sub(r * 2).context("bad crop")?;
        s.crop_h = s.height.checked_sub(bt * 2).context("bad crop")?;
    }
    ensure!(b.ue()? == 0 && b.ue()? == 0, "only 8-bit video is supported");
    s.log2_poc_lsb = b.ue()? + 4;
    ensure!(s.log2_poc_lsb <= 16, "bad SPS");
    let all = b.flag()?;
    for _ in if all { 0 } else { sub }..=sub {
        s.max_dec_minus1 = b.ue()?;
        b.ue()?;
        b.ue()?;
    }
    s.log2_min_cb_m3 = b.ue()?;
    s.log2_diff_cb = b.ue()?;
    s.log2_min_tb_m2 = b.ue()?;
    s.log2_diff_tb = b.ue()?;
    s.depth_inter = b.ue()?;
    s.depth_intra = b.ue()?;
    ensure!(s.log2_min_cb_m3 <= 3 && s.log2_diff_cb <= 3, "bad SPS");
    if b.flag()? {
        bail!("scaling lists are not supported");
    }
    s.amp = b.flag()?;
    s.sao = b.flag()?;
    s.pcm = b.flag()?;
    if s.pcm {
        s.pcm_luma_m1 = b.u(4)?;
        s.pcm_chroma_m1 = b.u(4)?;
        s.pcm_log2_min_m3 = b.ue()?;
        s.pcm_log2_diff = b.ue()?;
        s.pcm_no_filter = b.flag()?;
    }
    let n = b.ue()? as usize;
    ensure!(n <= 64, "bad SPS");
    for i in 0..n {
        let r = parse_rps(b, i, &s.rps, false)?.0;
        s.rps.push(r);
    }
    s.long_term = b.flag()?;
    if s.long_term {
        s.num_lt_sps = b.ue()?;
        ensure!(s.num_lt_sps == 0, "long-term references are not supported");
    }
    s.temporal_mvp = b.flag()?;
    s.strong_intra = b.flag()?;
    Ok(s)
}

#[derive(Clone, Default, Debug)]
pub struct Pps {
    pub id: u32,
    pub sps: u32,
    pub dependent_slices: bool,
    pub output_flag: bool,
    pub extra_bits: u32,
    pub sign_hiding: bool,
    pub cabac_init: bool,
    pub l0_m1: u32,
    pub l1_m1: u32,
    pub init_qp: i32,
    pub constrained_intra: bool,
    pub transform_skip: bool,
    pub cu_qp_delta: bool,
    pub cu_qp_depth: u32,
    pub cb_off: i32,
    pub cr_off: i32,
    pub slice_chroma_off: bool,
    pub weighted: bool,
    pub weighted_bi: bool,
    pub bypass: bool,
    pub wpp: bool,
    pub filter_slices: bool,
    pub db_override: bool,
    pub db_off: bool,
    pub beta: i32,
    pub tc: i32,
    pub lists_mod: bool,
    pub merge_m2: u32,
    pub hdr_ext: bool,
}

pub fn parse_pps(nal: &[u8]) -> Result<Pps> {
    let b = &mut Bits::new(nal);
    let mut p = Pps::default();
    p.id = b.ue()?;
    p.sps = b.ue()?;
    p.dependent_slices = b.flag()?;
    p.output_flag = b.flag()?;
    p.extra_bits = b.u(3)?;
    p.sign_hiding = b.flag()?;
    p.cabac_init = b.flag()?;
    p.l0_m1 = b.ue()?;
    p.l1_m1 = b.ue()?;
    p.init_qp = b.se()?;
    p.constrained_intra = b.flag()?;
    p.transform_skip = b.flag()?;
    p.cu_qp_delta = b.flag()?;
    if p.cu_qp_delta {
        p.cu_qp_depth = b.ue()?;
    }
    p.cb_off = b.se()?;
    p.cr_off = b.se()?;
    p.slice_chroma_off = b.flag()?;
    p.weighted = b.flag()?;
    p.weighted_bi = b.flag()?;
    p.bypass = b.flag()?;
    ensure!(!b.flag()?, "tiles are not supported");
    p.wpp = b.flag()?;
    p.filter_slices = b.flag()?;
    if b.flag()? {
        p.db_override = b.flag()?;
        p.db_off = b.flag()?;
        if !p.db_off {
            p.beta = b.se()?;
            p.tc = b.se()?;
        }
    }
    ensure!(!b.flag()?, "scaling lists are not supported");
    p.lists_mod = b.flag()?;
    p.merge_m2 = b.ue()?;
    p.hdr_ext = b.flag()?;
    Ok(p)
}

#[derive(Clone, Debug, Default)]
pub struct Slice {
    pub idr: bool,
    pub irap: bool,
    pub intra: bool,
    pub pps: u32,
    pub poc_lsb: u32,
    pub rps: Rps,
    /// Size in bits of the reference set coded in the slice header itself.
    pub rps_bits: u16,
    pub rps_ref_deltas: u8,
}

pub fn nal_type(nal: &[u8]) -> u8 {
    nal[0] >> 1 & 0x3F
}

pub fn first_in_picture(nal: &[u8]) -> bool {
    nal.get(2).is_some_and(|b| b & 0x80 != 0)
}

/// Parses the first slice header of a picture.
pub fn parse_slice(nal: &[u8], find: impl Fn(u32) -> Option<(Sps, Pps)>) -> Result<Slice> {
    let t = nal_type(nal);
    let b = &mut Bits::new(&nal[..nal.len().min(256)]);
    let mut s = Slice { idr: t == 19 || t == 20, irap: (16..=23).contains(&t), ..Default::default() };
    ensure!(b.flag()?, "expected the first slice of a picture");
    if s.irap {
        b.u(1)?;
    }
    s.pps = b.ue()?;
    let (sps, pps) = find(s.pps).context("slice before its parameter sets")?;
    b.u(pps.extra_bits)?;
    s.intra = b.ue()? == 2;
    if pps.output_flag {
        b.u(1)?;
    }
    if !s.idr {
        s.poc_lsb = b.u(sps.log2_poc_lsb)?;
        if !b.flag()? {
            let start = b.pos;
            (s.rps, s.rps_ref_deltas) = parse_rps(b, sps.rps.len(), &sps.rps, true)?;
            s.rps_bits = (b.pos - start) as u16;
        } else {
            let n = sps.rps.len();
            let bits = if n > 1 { usize::BITS - (n - 1).leading_zeros() } else { 0 };
            let i = b.u(bits)? as usize;
            s.rps = sps.rps.get(i).context("bad reference set index")?.clone();
        }
        if sps.long_term {
            ensure!(b.ue()? == 0, "long-term references are not supported");
        }
    }
    Ok(s)
}

/// Splits an Annex B stream into NAL units (without start codes).
pub fn nals(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i + 2] > 1 {
            i += 3;
        } else if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = vec![];
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(d.len(), |n| n - 3);
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s + 2 {
            out.push(&d[s..e]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 -> 0, 1, 2, 3
        let b = &mut Bits::new(&[0, 0, 0b1010_0110, 0b0100_0000]);
        assert_eq!((b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap()), (0, 1, 2, 3));
        let b = &mut Bits::new(&[0, 0, 0b0100_1100]);
        assert_eq!((b.se().unwrap(), b.se().unwrap()), (1, -1));
    }
    #[test]
    fn splits_nals_and_strips_emulation_bytes() {
        let d = [0, 0, 0, 1, 0x40, 1, 9, 0, 0, 1, 0x42, 1, 7, 7];
        assert_eq!(nals(&d), vec![&[0x40u8, 1, 9][..], &[0x42, 1, 7, 7]]);
        assert_eq!(Bits::new(&[1, 1, 0, 0, 3, 1, 5]).d, [0, 0, 1, 5]);
    }
}
