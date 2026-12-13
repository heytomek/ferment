//! ELF RPATH and interpreter relocation (Homebrew `extend/os/linux/keg_relocate.rb`).
//!
//! A string that fits in its old slot is written in place. A longer one goes into a new
//! read-only `PT_LOAD` segment appended to the file, which holds a copy of the program header
//! table (one entry longer, for the new segment itself), a copy of the dynamic string table
//! with the new RPATH appended, and the new interpreter path. `DT_STRTAB`, `DT_STRSZ`, the
//! RPATH entry, `PT_INTERP`, `PT_PHDR`, `e_phoff` and the `.dynstr`/`.interp` section headers
//! are updated to point there. The old bytes stay where they were, unused.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;

use memchr::memmem;

use crate::{Replacements, get_uint, malformed, put_uint};

const PT_LOAD: u64 = 1;
const PT_DYNAMIC: u64 = 2;
const PT_INTERP: u64 = 3;
const PT_PHDR: u64 = 6;
const PF_R: u64 = 4;
const DT_NULL: u64 = 0;
const DT_STRTAB: u64 = 5;
const DT_STRSZ: u64 = 10;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;
const SHT_PROGBITS: u64 = 1;
const SHT_STRTAB: u64 = 3;

/// Program header fields, indexed by the constants below.
type Phdr = [u64; 8];
const TYPE: usize = 0;
const FLAGS: usize = 1;
const OFFSET: usize = 2;
const VADDR: usize = 3;
const PADDR: usize = 4;
const FILESZ: usize = 5;
const MEMSZ: usize = 6;
const ALIGN: usize = 7;

/// ELF class (32/64-bit) and byte order.
#[derive(Clone, Copy)]
struct Class {
    is64: bool,
    le: bool,
}

impl Class {
    /// `(offset, size)` of each [`Phdr`] field inside one program header.
    fn phdr_fields(self) -> [(usize, usize); 8] {
        if self.is64 {
            [
                (0, 4),
                (4, 4),
                (8, 8),
                (16, 8),
                (24, 8),
                (32, 8),
                (40, 8),
                (48, 8),
            ]
        } else {
            [
                (0, 4),
                (24, 4),
                (4, 4),
                (8, 4),
                (12, 4),
                (16, 4),
                (20, 4),
                (28, 4),
            ]
        }
    }
}

/// Rewrites the RPATH/RUNPATH and the interpreter of the dynamic ELF file at `path` like
/// Homebrew does when pouring on Linux.
///
/// New RPATH: the old one split on `:`, `repl` applied to each entry, only entries starting
/// with `prefix` or `$ORIGIN` kept, `<prefix>/lib` appended when missing, and (unless
/// `keg_is_gcc`) a trailing `lib/gcc/<N>` turned into `lib/gcc/current`. It is stored as
/// `DT_RPATH` (Homebrew forces RPATH over RUNPATH). New interpreter: `<prefix>/lib/ld.so` when
/// that file can be opened, else the old one with `repl` applied. Statically linked files
/// (no `PT_DYNAMIC`) are left alone. Returns whether the file changed;
/// [`io::ErrorKind::InvalidData`] when the headers do not parse.
pub fn relocate_elf_file(
    path: &Path,
    prefix: &Path,
    repl: &Replacements,
    keg_is_gcc: bool,
) -> io::Result<bool> {
    let bad = |what: &str| malformed(path, what);
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let read = |at: u64, len: u64, what: &str| -> io::Result<Vec<u8>> {
        if at.checked_add(len).is_none_or(|end| end > file_len) {
            return Err(bad(what));
        }
        let mut buf = vec![0u8; len as usize];
        file.read_exact_at(&mut buf, at)?;
        Ok(buf)
    };

    let ehdr = read(0, file_len.min(64), "truncated ELF header")?;
    if !ehdr.starts_with(b"\x7fELF") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not an ELF file; pass only files that classify() reports as ELF",
                path.display()
            ),
        ));
    }
    let class = match (ehdr.get(4), ehdr.get(5)) {
        (Some(1 | 2), Some(1 | 2)) => Class {
            is64: ehdr[4] == 2,
            le: ehdr[5] == 1,
        },
        _ => return Err(bad("unknown ELF class or byte order")),
    };
    let (w, le) = (if class.is64 { 8 } else { 4 }, class.le);
    let (phoff_at, shoff_at, phent_at) = if class.is64 {
        (32, 40, 54)
    } else {
        (28, 32, 42)
    };
    let header = |at: usize, size: usize| {
        get_uint(&ehdr, at, size, le).ok_or_else(|| bad("truncated ELF header"))
    };
    let (phoff, shoff) = (header(phoff_at, w)?, header(shoff_at, w)?);
    let (phentsize, phnum) = (header(phent_at, 2)?, header(phent_at + 2, 2)?);
    let (shentsize, shnum) = (header(phent_at + 4, 2)?, header(phent_at + 6, 2)?);
    // Relocatable objects (`.o`, ET_REL) have no program headers and nothing to relocate.
    if phnum == 0 {
        return Ok(false);
    }
    if phentsize != if class.is64 { 56 } else { 32 } {
        return Err(bad("unexpected program header size"));
    }

    let phbuf = read(phoff, phnum * phentsize, "program headers outside the file")?;
    let fields = class.phdr_fields();
    let phdrs: Vec<Phdr> = phbuf
        .chunks_exact(phentsize as usize)
        .map(|raw| {
            let mut ph = [0u64; 8];
            for (slot, (at, size)) in ph.iter_mut().zip(fields) {
                *slot = get_uint(raw, at, size, le)?;
            }
            Some(ph)
        })
        .collect::<Option<_>>()
        .ok_or_else(|| bad("truncated program header"))?;
    let Some(dynamic) = phdrs.iter().find(|ph| ph[TYPE] == PT_DYNAMIC) else {
        return Ok(false);
    };
    let dynbuf = read(
        dynamic[OFFSET],
        dynamic[FILESZ],
        "dynamic segment outside the file",
    )?;

    // Byte positions (inside `dynbuf`) of the entries we may update.
    let (mut strtab_slot, mut strsz_slot, mut rpath_slots) = (None, None, Vec::new());
    let (mut runpath_index, mut rpath_index) = (None, None);
    for at in (0..dynbuf.len() / (2 * w)).map(|i| i * 2 * w) {
        let (tag, val) = (
            get_uint(&dynbuf, at, w, le),
            get_uint(&dynbuf, at + w, w, le),
        );
        let (Some(tag), Some(val)) = (tag, val) else {
            break;
        };
        match tag {
            DT_NULL => break,
            DT_STRTAB => strtab_slot = Some((at, val)),
            DT_STRSZ => strsz_slot = Some((at, val)),
            DT_RPATH => {
                rpath_slots.push(at);
                rpath_index.get_or_insert(val);
            }
            DT_RUNPATH => {
                rpath_slots.push(at);
                runpath_index.get_or_insert(val);
            }
            _ => {}
        }
    }
    let rpath_index = runpath_index.or(rpath_index);
    let loads: Vec<&Phdr> = phdrs.iter().filter(|ph| ph[TYPE] == PT_LOAD).collect();

    let (mut strtab_off, mut strtab_len, mut old_rpath) = (0, 0, None);
    if let Some(index) = rpath_index {
        let ((_, strtab_vaddr), (_, strsz)) = strtab_slot
            .zip(strsz_slot)
            .ok_or_else(|| bad("RPATH without DT_STRTAB/DT_STRSZ"))?;
        strtab_off = loads
            .iter()
            .find(|ph| ph[VADDR] <= strtab_vaddr && strtab_vaddr - ph[VADDR] < ph[FILESZ])
            .map(|ph| ph[OFFSET] + (strtab_vaddr - ph[VADDR]))
            .ok_or_else(|| bad("DT_STRTAB outside every PT_LOAD"))?;
        if strtab_off
            .checked_add(strsz)
            .is_none_or(|end| end > file_len)
        {
            return Err(bad("string table outside the file"));
        }
        if index > strsz {
            return Err(bad("RPATH outside DT_STRTAB"));
        }
        strtab_len = strsz;
        // Only the RPATH string, read up to its NUL: the whole table of a large library
        // can be megabytes.
        let mut rpath = Vec::new();
        let mut at = index;
        loop {
            if at == strsz {
                return Err(bad("unterminated RPATH"));
            }
            let piece = read(strtab_off + at, (strsz - at).min(4096), "string table")?;
            if let Some(nul) = memchr::memchr(0, &piece) {
                rpath.extend_from_slice(&piece[..nul]);
                break;
            }
            rpath.extend_from_slice(&piece);
            at += piece.len() as u64;
        }
        old_rpath = Some(rpath);
    }
    let interp = phdrs.iter().position(|ph| ph[TYPE] == PT_INTERP);
    let old_interp = match interp {
        Some(i) => {
            let mut s = read(
                phdrs[i][OFFSET],
                phdrs[i][FILESZ],
                "interpreter outside the file",
            )?;
            s.truncate(memchr::memchr(0, &s).unwrap_or(s.len()));
            Some(s)
        }
        None => None,
    };

    let prefix = prefix.as_os_str().as_bytes();
    let new_rpath = old_rpath.as_ref().map(|old| {
        let lib = [prefix, b"/lib"].concat();
        let mut entries: Vec<Vec<u8>> = old
            .split(|&b| b == b':')
            .map(|entry| repl.apply(entry).unwrap_or_else(|| entry.to_vec()))
            .filter(|entry| entry.starts_with(prefix) || entry.starts_with(b"$ORIGIN"))
            .collect();
        if !entries.contains(&lib) {
            entries.push(lib);
        }
        if !keg_is_gcc {
            for entry in &mut entries {
                if let Some(at) = memmem::rfind(entry, b"lib/gcc/") {
                    let version = &entry[at + 8..];
                    if !version.is_empty() && version.iter().all(u8::is_ascii_digit) {
                        entry.truncate(at + 8);
                        entry.extend_from_slice(b"current");
                    }
                }
            }
        }
        entries.join(&b':')
    });
    let new_rpath = new_rpath.filter(|new| Some(new) != old_rpath.as_ref());
    let new_interp = old_interp.as_ref().map(|old| {
        let ld_so = [prefix, b"/lib/ld.so"].concat();
        if File::open(std::ffi::OsStr::from_bytes(&ld_so)).is_ok() {
            ld_so
        } else {
            repl.apply(old).unwrap_or_else(|| old.clone())
        }
    });
    let new_interp = new_interp.filter(|new| Some(new) != old_interp.as_ref());
    if new_rpath.is_none() && new_interp.is_none() {
        return Ok(false);
    }

    // Writes made at the end, after every check passed: (file offset, bytes).
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut new_dyn = dynbuf.clone();
    let mut grow_rpath = None;
    if let (Some(new), Some(index), Some(old)) = (&new_rpath, rpath_index, &old_rpath) {
        for &slot in &rpath_slots {
            put_uint(&mut new_dyn, slot, w, le, DT_RPATH).ok_or_else(|| bad("dynamic entry"))?;
        }
        if new.len() <= old.len() {
            let mut bytes = new.clone();
            bytes.resize(old.len() + 1, 0);
            patches.push((strtab_off + index, bytes));
        } else {
            grow_rpath = Some(new);
        }
    }
    let mut grow_interp = None;
    if let (Some(new), Some(i)) = (&new_interp, interp) {
        if (new.len() as u64) < phdrs[i][FILESZ] {
            let mut bytes = new.clone();
            bytes.resize(phdrs[i][FILESZ] as usize, 0);
            patches.push((phdrs[i][OFFSET], bytes));
        } else {
            grow_interp = Some(new);
        }
    }

    let mut new_ehdr = ehdr.clone();
    let mut shdr_edit = None;
    if grow_rpath.is_some() || grow_interp.is_some() {
        // The new segment holds a copy of the string table with the longer RPATH appended.
        let strtab = match grow_rpath {
            Some(_) => read(strtab_off, strtab_len, "string table outside the file")?,
            None => Vec::new(),
        };
        let first = loads.first().ok_or_else(|| bad("no PT_LOAD segment"))?;
        let align = loads
            .iter()
            .map(|ph| ph[ALIGN])
            .max()
            .unwrap_or(0)
            .max(0x1000);
        if !align.is_power_of_two() {
            return Err(bad("PT_LOAD alignment is not a power of two"));
        }
        let max_end = loads
            .iter()
            .map(|ph| ph[VADDR].checked_add(ph[MEMSZ]))
            .collect::<Option<Vec<_>>>()
            .and_then(|ends| ends.into_iter().max())
            .and_then(|end| end.checked_next_multiple_of(align))
            .ok_or_else(|| bad("PT_LOAD beyond the address space"))?;

        let table_len = (phnum + 1) * phentsize;
        let mut seg = vec![0u8; table_len.next_multiple_of(16) as usize];
        let dynstr_rel = grow_rpath.map(|new| {
            let rel = seg.len() as u64;
            seg.extend_from_slice(&strtab);
            seg.extend_from_slice(new);
            seg.push(0);
            rel
        });
        let interp_rel = grow_interp.map(|new| {
            let rel = seg.len() as u64;
            seg.extend_from_slice(new);
            seg.push(0);
            rel
        });
        let end = file_len.next_multiple_of(16);
        let placed = if interp.is_some() {
            // An executable: kernels before Linux 5.18 compute AT_PHDR as
            // (first PT_LOAD vaddr - its offset) + e_phoff, so keep that difference.
            let delta = first[VADDR]
                .checked_sub(first[OFFSET])
                .filter(|d| d % align == 0);
            let delta =
                delta.ok_or_else(|| bad("first PT_LOAD is not congruent to its file offset"))?;
            let offset = end.max(max_end.saturating_sub(delta));
            offset.checked_add(delta).map(|vaddr| (offset, vaddr))
        } else {
            max_end.checked_add(end % align).map(|vaddr| (end, vaddr))
        };
        // The gap before the segment is a sparse hole; refuse absurd layouts.
        let (offset, vaddr) = placed
            .filter(|(offset, vaddr)| {
                offset - end < 1 << 30 && vaddr.checked_add(1 << 32).is_some()
            })
            .ok_or_else(|| bad("no address space for a new PT_LOAD segment"))?;

        let mut new_phdrs = phdrs.clone();
        for ph in &mut new_phdrs {
            if ph[TYPE] == PT_PHDR {
                (ph[OFFSET], ph[VADDR], ph[PADDR], ph[FILESZ], ph[MEMSZ]) =
                    (offset, vaddr, vaddr, table_len, table_len);
            }
        }
        if let (Some(rel), Some(i), Some(new)) = (interp_rel, interp, grow_interp) {
            let ph = &mut new_phdrs[i];
            let len = new.len() as u64 + 1;
            (ph[OFFSET], ph[VADDR], ph[PADDR], ph[FILESZ], ph[MEMSZ]) =
                (offset + rel, vaddr + rel, vaddr + rel, len, len);
        }
        let last_load = new_phdrs
            .iter()
            .rposition(|ph| ph[TYPE] == PT_LOAD)
            .unwrap_or(0);
        let seg_len = seg.len() as u64;
        let mut load = [0u64; 8];
        (load[TYPE], load[FLAGS], load[OFFSET], load[VADDR]) = (PT_LOAD, PF_R, offset, vaddr);
        (load[PADDR], load[FILESZ], load[MEMSZ], load[ALIGN]) = (vaddr, seg_len, seg_len, align);
        new_phdrs.insert(last_load + 1, load);
        for (raw, ph) in seg.chunks_exact_mut(phentsize as usize).zip(&new_phdrs) {
            for (value, (at, size)) in ph.iter().zip(fields) {
                put_uint(raw, at, size, le, *value).ok_or_else(|| bad("program header"))?;
            }
        }
        put_uint(&mut new_ehdr, phoff_at, w, le, offset).ok_or_else(|| bad("ELF header"))?;
        put_uint(&mut new_ehdr, phent_at + 2, 2, le, phnum + 1).ok_or_else(|| bad("ELF header"))?;

        let new_strsz = grow_rpath.map(|new| (strtab.len() + new.len() + 1) as u64);
        if let (Some(rel), Some(strsz), Some((strtab_at, _)), Some((strsz_at, _))) =
            (dynstr_rel, new_strsz, strtab_slot, strsz_slot)
        {
            let fix =
                |buf: &mut Vec<u8>, at: usize, value: u64| put_uint(buf, at + w, w, le, value);
            fix(&mut new_dyn, strtab_at, vaddr + rel).ok_or_else(|| bad("dynamic entry"))?;
            fix(&mut new_dyn, strsz_at, strsz).ok_or_else(|| bad("dynamic entry"))?;
            for &slot in &rpath_slots {
                fix(&mut new_dyn, slot, strtab.len() as u64).ok_or_else(|| bad("dynamic entry"))?;
            }
        }

        // Section headers are not used by the loader, but readelf and debuggers read them.
        if shoff != 0 && shnum != 0 && shentsize == if class.is64 { 64 } else { 40 } {
            let old = read(shoff, shnum * shentsize, "section headers outside the file")?;
            let mut shbuf = old.clone();
            let (addr_at, off_at, size_at) = if class.is64 {
                (16, 24, 32)
            } else {
                (12, 16, 20)
            };
            let strtab_vaddr = strtab_slot.map_or(0, |(_, v)| v);
            let old_interp_off = interp.map_or(0, |i| phdrs[i][OFFSET]);
            for raw in shbuf.chunks_exact_mut(shentsize as usize) {
                let get = |at, size| get_uint(raw, at, size, le).unwrap_or(0);
                let (kind, addr, off) = (get(4, 4), get(addr_at, w), get(off_at, w));
                let moved = match (dynstr_rel, new_strsz, interp_rel, grow_interp) {
                    (Some(rel), Some(size), ..)
                        if kind == SHT_STRTAB && off == strtab_off && addr == strtab_vaddr =>
                    {
                        Some((rel, size))
                    }
                    (.., Some(rel), Some(new)) if kind == SHT_PROGBITS && off == old_interp_off => {
                        Some((rel, new.len() as u64 + 1))
                    }
                    _ => None,
                };
                if let Some((rel, size)) = moved {
                    put_uint(raw, addr_at, w, le, vaddr + rel);
                    put_uint(raw, off_at, w, le, offset + rel);
                    put_uint(raw, size_at, w, le, size);
                }
            }
            shdr_edit = Some((shoff, old, shbuf));
        }
        patches.push((offset, seg));
    }
    drop(file);

    crate::with_writable(path, || {
        let file = OpenOptions::new().write(true).open(path)?;
        // New data first, then the headers that point at it.
        for (at, bytes) in &patches {
            file.write_all_at(bytes, *at)?;
        }
        crate::write_changed(&file, dynamic[OFFSET], &dynbuf, &new_dyn)?;
        if let Some((at, old, new)) = &shdr_edit {
            crate::write_changed(&file, *at, old, new)?;
        }
        crate::write_changed(&file, 0, &ehdr, &new_ehdr)
    })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const RPATH: &str = "@@HOMEBREW_PREFIX@@/opt/gcc/lib/gcc/13:/usr/lib:$ORIGIN/../lib";
    const INTERP: &str = "@@HOMEBREW_PREFIX@@/lib/ld.so";

    fn le64(buf: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(buf[at..at + 8].try_into().unwrap())
    }

    fn set(buf: &mut Vec<u8>, at: usize, bytes: &[u8]) {
        if buf.len() < at + bytes.len() {
            buf.resize(at + bytes.len(), 0);
        }
        buf[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn phdr(kind: u32, offset: u64, size: u64, align: u64) -> Vec<u8> {
        let mut ph = Vec::new();
        ph.extend_from_slice(&kind.to_le_bytes());
        ph.extend_from_slice(&4u32.to_le_bytes());
        for value in [offset, offset, offset, size, size, align] {
            ph.extend_from_slice(&value.to_le_bytes());
        }
        ph
    }

    /// A 64-bit little-endian ET_DYN image with one PT_LOAD at vaddr == offset. With
    /// `with_interp` it also has PT_PHDR and PT_INTERP (a PIE executable).
    fn image(with_interp: bool, tag: u64) -> Vec<u8> {
        image_with_rpath(with_interp, tag, RPATH)
    }

    /// [`image`] with another RPATH string.
    fn image_with_rpath(with_interp: bool, tag: u64, rpath: &str) -> Vec<u8> {
        let nph: u64 = if with_interp { 4 } else { 2 };
        let interp_off = 64 + nph * 56;
        let dynstr_off = (interp_off + if with_interp { 30 } else { 0 }).next_multiple_of(8);
        let dynstr = format!("\0libc.so.6\0{rpath}\0");
        let dyn_off = (dynstr_off + dynstr.len() as u64).next_multiple_of(8);
        let dyn_len = 5 * 16;
        let sh_off = dyn_off + dyn_len;
        let load_len = sh_off;
        let mut buf = Vec::new();
        set(&mut buf, 0, b"\x7fELF\x02\x01\x01");
        set(&mut buf, 16, &3u16.to_le_bytes());
        set(&mut buf, 18, &183u16.to_le_bytes());
        set(&mut buf, 32, &64u64.to_le_bytes());
        set(&mut buf, 40, &sh_off.to_le_bytes());
        set(&mut buf, 52, &64u16.to_le_bytes());
        set(&mut buf, 54, &56u16.to_le_bytes());
        set(&mut buf, 56, &(nph as u16).to_le_bytes());
        set(&mut buf, 58, &64u16.to_le_bytes());
        set(&mut buf, 60, &3u16.to_le_bytes());
        let mut phdrs = Vec::new();
        if with_interp {
            phdrs.extend(phdr(PT_PHDR as u32, 64, nph * 56, 8));
            phdrs.extend(phdr(PT_INTERP as u32, interp_off, 30, 1));
        }
        phdrs.extend(phdr(PT_LOAD as u32, 0, load_len, 0x1000));
        phdrs.extend(phdr(PT_DYNAMIC as u32, dyn_off, dyn_len, 8));
        set(&mut buf, 64, &phdrs);
        if with_interp {
            set(
                &mut buf,
                interp_off as usize,
                format!("{INTERP}\0").as_bytes(),
            );
        }
        set(&mut buf, dynstr_off as usize, dynstr.as_bytes());
        let entries = [
            (1u64, 1u64),
            (DT_STRTAB, dynstr_off),
            (DT_STRSZ, dynstr.len() as u64),
            (tag, 11),
            (0, 0),
        ];
        for (i, (t, v)) in entries.iter().enumerate() {
            set(&mut buf, dyn_off as usize + i * 16, &t.to_le_bytes());
            set(&mut buf, dyn_off as usize + i * 16 + 8, &v.to_le_bytes());
        }
        // Section headers: NULL, .dynstr, .interp.
        let mut sh = vec![0u8; 3 * 64];
        sh[64 + 4..64 + 8].copy_from_slice(&3u32.to_le_bytes());
        for at in [64 + 16, 64 + 24] {
            sh[at..at + 8].copy_from_slice(&dynstr_off.to_le_bytes());
        }
        sh[64 + 32..64 + 40].copy_from_slice(&(dynstr.len() as u64).to_le_bytes());
        sh[128 + 4..128 + 8].copy_from_slice(&1u32.to_le_bytes());
        for at in [128 + 16, 128 + 24] {
            sh[at..at + 8].copy_from_slice(&interp_off.to_le_bytes());
        }
        sh[128 + 32..128 + 40].copy_from_slice(&30u64.to_le_bytes());
        set(&mut buf, sh_off as usize, &sh);
        buf
    }

    /// What the loader would see, read independently of the code under test.
    struct View {
        rpath: String,
        rpath_tag: u64,
        interp: Option<String>,
        phdrs: Vec<[u64; 6]>, // type, offset, vaddr, filesz, memsz, align
        phoff: u64,
        dynstr_section_off: u64,
    }

    fn view(buf: &[u8]) -> View {
        let cstr = |at: usize| {
            let s = &buf[at..];
            String::from_utf8(s[..s.iter().position(|&b| b == 0).unwrap()].to_vec()).unwrap()
        };
        let phoff = le64(buf, 32);
        let phnum = u16::from_le_bytes([buf[56], buf[57]]) as usize;
        let phdrs: Vec<[u64; 6]> = (0..phnum)
            .map(|i| {
                let at = phoff as usize + i * 56;
                let kind = u32::from_le_bytes(buf[at..at + 4].try_into().unwrap()) as u64;
                [
                    kind,
                    le64(buf, at + 8),
                    le64(buf, at + 16),
                    le64(buf, at + 32),
                    le64(buf, at + 40),
                    le64(buf, at + 48),
                ]
            })
            .collect();
        let to_off = |vaddr: u64| {
            let ph = phdrs
                .iter()
                .find(|p| p[0] == PT_LOAD && p[2] <= vaddr && vaddr < p[2] + p[3])
                .unwrap();
            (ph[1] + vaddr - ph[2]) as usize
        };
        let dynamic = phdrs.iter().find(|p| p[0] == PT_DYNAMIC).unwrap();
        let (mut strtab, mut rpath, mut rpath_tag) = (0, 0, 0);
        for i in 0.. {
            let at = dynamic[1] as usize + i * 16;
            match le64(buf, at) {
                0 => break,
                DT_STRTAB => strtab = le64(buf, at + 8),
                tag @ (DT_RPATH | DT_RUNPATH) => (rpath_tag, rpath) = (tag, le64(buf, at + 8)),
                _ => {}
            }
        }
        let interp = phdrs.iter().find(|p| p[0] == PT_INTERP).map(|p| {
            assert_eq!(
                to_off(p[2]),
                p[1] as usize,
                "PT_INTERP must be mapped at its file offset"
            );
            cstr(p[1] as usize)
        });
        let shoff = le64(buf, 40) as usize;
        View {
            rpath: cstr(to_off(strtab) + rpath as usize),
            rpath_tag,
            interp,
            phoff,
            dynstr_section_off: le64(buf, shoff + 64 + 24),
            phdrs,
        }
    }

    fn relocate(input: &[u8], prefix: &Path, gcc: bool) -> (bool, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        fs::write(&path, input).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
        let repl = Replacements::new(vec![(
            "@@HOMEBREW_PREFIX@@".into(),
            prefix.to_str().unwrap().into(),
        )]);
        let changed = relocate_elf_file(&path, prefix, &repl, gcc).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o555
        );
        (changed, fs::read(&path).unwrap())
    }

    #[test]
    fn rewrites_in_place_when_strings_fit() {
        let input = image(true, DT_RUNPATH);
        let (changed, out) = relocate(&input, Path::new("/p"), false);
        assert!(changed);
        assert_eq!(out.len(), input.len());
        let v = view(&out);
        assert_eq!(v.rpath, "/p/opt/gcc/lib/gcc/current:$ORIGIN/../lib:/p/lib");
        assert_eq!(v.rpath_tag, DT_RPATH);
        assert_eq!(v.interp.as_deref(), Some("/p/lib/ld.so"));
        assert_eq!(v.phoff, 64);
        assert_eq!(
            relocate(&out, Path::new("/p"), false),
            (false, out.clone()),
            "idempotent"
        );
    }

    #[test]
    fn keeps_versioned_gcc_path_for_gcc_keg() {
        let (_, out) = relocate(&image(false, DT_RPATH), Path::new("/p"), true);
        assert_eq!(
            view(&out).rpath,
            "/p/opt/gcc/lib/gcc/13:$ORIGIN/../lib:/p/lib"
        );
    }

    #[test]
    fn grows_into_a_new_segment_for_executables() {
        let prefix = Path::new("/home/linuxbrew/.linuxbrew/a/longer/prefix");
        let input = image(true, DT_RUNPATH);
        let (changed, out) = relocate(&input, prefix, false);
        assert!(changed);
        assert_eq!(out[..16], input[..16]);
        let v = view(&out);
        let p = prefix.display();
        assert_eq!(
            v.rpath,
            format!("{p}/opt/gcc/lib/gcc/current:$ORIGIN/../lib:{p}/lib")
        );
        assert_eq!(v.rpath_tag, DT_RPATH);
        assert_eq!(v.interp, Some(format!("{p}/lib/ld.so")));
        let loads: Vec<_> = v.phdrs.iter().filter(|ph| ph[0] == PT_LOAD).collect();
        assert_eq!(loads.len(), 2);
        let (old, new) = (loads[0], loads[1]);
        assert!(
            new[2] >= (old[2] + old[4]).next_multiple_of(0x1000),
            "new segment starts on a fresh page"
        );
        assert_eq!(
            new[2] - new[1],
            old[2] - old[1],
            "same vaddr-offset delta as the first PT_LOAD"
        );
        assert!(
            new[1] <= v.phoff && v.phoff + v.phdrs.len() as u64 * 56 <= new[1] + new[3],
            "phdrs inside it"
        );
        let pt_phdr = v.phdrs.iter().find(|ph| ph[0] == PT_PHDR).unwrap();
        assert_eq!(
            (pt_phdr[1], pt_phdr[3]),
            (v.phoff, v.phdrs.len() as u64 * 56)
        );
        assert_eq!(pt_phdr[2] - pt_phdr[1], new[2] - new[1]);
        assert!(
            v.dynstr_section_off >= new[1],
            ".dynstr section header follows the move"
        );
        assert!(!relocate(&out, prefix, false).0, "idempotent");
    }

    #[test]
    fn grows_libraries_without_padding_the_file() {
        let prefix = Path::new("/home/linuxbrew/.linuxbrew/a/longer/prefix");
        let input = image(false, DT_RPATH);
        let (_, out) = relocate(&input, prefix, false);
        let v = view(&out);
        assert!(
            v.rpath
                .starts_with(&format!("{}/opt/gcc", prefix.display()))
        );
        let new = v.phdrs.iter().filter(|ph| ph[0] == PT_LOAD).nth(1).unwrap();
        assert_eq!(new[1], (input.len() as u64).next_multiple_of(16));
        assert_eq!(
            new[2] % new[5],
            new[1] % new[5],
            "vaddr congruent to offset"
        );
        assert_eq!(out.len() as u64, new[1] + new[3]);
    }

    #[test]
    fn prefers_existing_ld_so_in_prefix() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("lib")).unwrap();
        fs::write(dir.path().join("lib/ld.so"), b"").unwrap();
        let mut input = image(true, DT_RPATH);
        let at = input
            .windows(INTERP.len())
            .position(|w| w == INTERP.as_bytes())
            .unwrap();
        input[at..at + 3].copy_from_slice(b"/x/");
        let (_, out) = relocate(&input, dir.path(), false);
        assert_eq!(
            view(&out).interp,
            Some(format!("{}/lib/ld.so", dir.path().display()))
        );
    }

    /// The RPATH is read in 4 KiB pieces: one that spans several pieces is read whole, in
    /// place and when it grows, and one without a NUL before `DT_STRSZ` is rejected.
    #[test]
    fn reads_rpaths_longer_than_one_read() {
        let entries: Vec<String> = (0..400)
            .map(|i| format!("@@HOMEBREW_PREFIX@@/lib/dir{i:04}"))
            .collect();
        let rpath = entries.join(":");
        assert!(rpath.len() > 2 * 4096);
        let input = image_with_rpath(false, DT_RPATH, &rpath);
        for prefix in ["/p", "/a/much/longer/prefix/than/the/placeholder/itself"] {
            let (changed, out) = relocate(&input, Path::new(prefix), false);
            assert!(changed);
            let expected: Vec<String> = entries
                .iter()
                .map(|entry| entry.replace("@@HOMEBREW_PREFIX@@", prefix))
                .chain([format!("{prefix}/lib")])
                .collect();
            assert_eq!(view(&out).rpath, expected.join(":"), "prefix {prefix}");
        }

        // DT_STRSZ one byte short: the RPATH has no NUL inside the string table.
        let strsz = format!("\0libc.so.6\0{rpath}\0").len() as u64;
        let entry = [DT_STRSZ.to_le_bytes(), strsz.to_le_bytes()].concat();
        let at = memmem::find(&input, &entry).unwrap() + 8;
        let mut unterminated = input.clone();
        unterminated[at..at + 8].copy_from_slice(&(strsz - 1).to_le_bytes());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, &unterminated).unwrap();
        let repl = Replacements::new(vec![("@@HOMEBREW_PREFIX@@".into(), "/p".into())]);
        let err = relocate_elf_file(&path, Path::new("/p"), &repl, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("unterminated RPATH"), "{err}");
    }

    #[test]
    fn static_and_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let repl = Replacements::new(vec![("@@HOMEBREW_PREFIX@@".into(), "/p".into())]);
        let mut static_elf = image(false, DT_RPATH);
        static_elf[64..68].copy_from_slice(&0u32.to_le_bytes()); // PT_LOAD -> PT_NULL
        static_elf[64 + 56..64 + 60].copy_from_slice(&0u32.to_le_bytes()); // PT_DYNAMIC -> PT_NULL
        fs::write(&path, &static_elf).unwrap();
        assert!(!relocate_elf_file(&path, Path::new("/p"), &repl, false).unwrap());

        let mut object = image(false, DT_RPATH);
        object[54..58].copy_from_slice(&[0; 4]); // e_phentsize = e_phnum = 0, like a `.o`
        fs::write(&path, &object).unwrap();
        assert!(!relocate_elf_file(&path, Path::new("/p"), &repl, false).unwrap());

        let mut bad = image(true, DT_RPATH);
        bad[32..40].copy_from_slice(&u64::MAX.to_le_bytes()); // e_phoff
        fs::write(&path, &bad).unwrap();
        let err = relocate_elf_file(&path, Path::new("/p"), &repl, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

        // Garbage never panics.
        let good = image(true, DT_RUNPATH);
        for seed in 0..300u64 {
            let mut junk = good.clone();
            for i in 0..8 {
                let at = (seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(i * 7)
                    % junk.len() as u64) as usize;
                junk[at] ^= (seed as u8).wrapping_add(i as u8) | 1;
            }
            fs::write(&path, &junk).unwrap();
            let _ = relocate_elf_file(
                &path,
                Path::new("/home/linuxbrew/.linuxbrew/x"),
                &repl,
                false,
            );
        }
    }
}
