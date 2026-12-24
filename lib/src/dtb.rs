//! Flattened device tree parsing.

use crate::{cpu::MAX_CPUS, trap};
use core::{ptr, slice, str};

const FDT_MAGIC: u32 = 0xD00D_FEED;
const HEADER_LEN: usize = 40;
const MIN_VERSION: u32 = 17;

const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;

const MAX_DEPTH: usize = 32;
const MAX_RANGES: usize = 32;

const DEFAULT_ADDR_CELLS: usize = 2;
const DEFAULT_SIZE_CELLS: usize = 1;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Null,
    BadMagic(u32),
    BadVersion(u32),
    BadHeader,
    BadReserve,
    BadStruct,
    BadString,
    BadCells,
    BadToken(u32),
    TooDeep,
    TooManyMem,
    TooManyMemreserve,
    TooManyHarts,
    HartTooLarge,
    BadPlic,
}

#[derive(Copy, Clone)]
pub struct Range {
    pub base: u64,
    pub size: u64,
}

impl Range {
    const EMPTY: Self = Self { base: 0, size: 0 };
}

/// A platform-level interrupt controller.
#[derive(Copy, Clone)]
pub struct Plic {
    /// Where the registers are.
    pub reg: Range,
    /// Highest interrupt source ID. IDs start at 1.
    pub sources: u32,
}

pub struct Info<'a> {
    /// The whole device tree blob.
    pub blob: &'a [u8],
    pub model: Option<&'a str>,
    pub boot_cpuid: u32,
    /// How many times a second the `time` CSR counts up.
    pub timebase_freq: Option<u64>,
    /// The first PLIC in the tree.
    pub plic: Option<Plic>,
    mem: [Range; MAX_RANGES],
    mem_len: usize,
    memreserve: [Range; MAX_RANGES],
    memreserve_len: usize,
    harts: [usize; MAX_CPUS],
    /// The context of `plic` that interrupts each hart in `harts`.
    plic_contexts: [Option<u32>; MAX_CPUS],
    hart_len: usize,
}

impl<'a> Info<'a> {
    const fn empty(blob: &'a [u8], boot_cpuid: u32) -> Self {
        Self {
            blob,
            model: None,
            boot_cpuid,
            timebase_freq: None,
            plic: None,
            mem: [Range::EMPTY; MAX_RANGES],
            mem_len: 0,
            memreserve: [Range::EMPTY; MAX_RANGES],
            memreserve_len: 0,
            harts: [0; MAX_CPUS],
            plic_contexts: [None; MAX_CPUS],
            hart_len: 0,
        }
    }

    pub fn mem(&self) -> &[Range] {
        &self.mem[..self.mem_len]
    }

    /// Memory the kernel must leave alone: the memory reservation block and the children of
    /// `/reserved-memory` that have a fixed address.
    pub fn memreserve(&self) -> &[Range] {
        &self.memreserve[..self.memreserve_len]
    }

    pub fn harts(&self) -> &[usize] {
        &self.harts[..self.hart_len]
    }

    /// Returns the context of [`plic`](Self::plic) that raises supervisor interrupts on `hart`.
    pub fn plic_context(&self, hart: usize) -> Option<u32> {
        let idx = self.harts().iter().position(|&other| other == hart)?;
        self.plic_contexts[idx]
    }

    const fn push_mem(&mut self, range: Range) -> Result<(), Error> {
        if self.mem_len == self.mem.len() {
            return Err(Error::TooManyMem);
        }

        self.mem[self.mem_len] = range;
        self.mem_len += 1;
        Ok(())
    }

    const fn push_memreserve(&mut self, range: Range) -> Result<(), Error> {
        if self.memreserve_len == self.memreserve.len() {
            return Err(Error::TooManyMemreserve);
        }

        self.memreserve[self.memreserve_len] = range;
        self.memreserve_len += 1;
        Ok(())
    }

    /// Returns the index of `hart` in `harts`.
    fn push_hart(&mut self, hart: usize) -> Result<usize, Error> {
        if let Some(idx) = self.harts().iter().position(|&other| other == hart) {
            return Ok(idx);
        }

        if self.hart_len == self.harts.len() {
            return Err(Error::TooManyHarts);
        }

        self.harts[self.hart_len] = hart;
        self.hart_len += 1;
        Ok(self.hart_len - 1)
    }
}

struct Header {
    total: usize,
    struct_off: usize,
    strings_off: usize,
    reserve_off: usize,
    strings_len: usize,
    struct_len: usize,
    boot_cpuid: u32,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Kind {
    Other,
    Memory,
    Reserved,
    Cpu,
    /// The IC built into a hart.
    CpuIntc,
    Plic,
}

#[derive(Copy, Clone)]
struct Node<'a> {
    name: &'a str,
    parent_addr: usize,
    parent_size: usize,
    addr_cells: usize,
    size_cells: usize,
    kind: Kind,
    reg: Option<&'a [u8]>,
    status: Option<&'a str>,
    phandle: Option<u32>,
    /// Phandle of the `CpuIntc` child of a `Cpu` node.
    intc: Option<u32>,
    /// `riscv,ndev` of a `Plic` node.
    ndev: Option<u32>,
    /// `interrupts-extended` of a `Plic` node.
    irqs: Option<&'a [u8]>,
}

impl<'a> Node<'a> {
    const EMPTY: Self = Self {
        name: "",
        parent_addr: DEFAULT_ADDR_CELLS,
        parent_size: DEFAULT_SIZE_CELLS,
        addr_cells: DEFAULT_ADDR_CELLS,
        size_cells: DEFAULT_SIZE_CELLS,
        kind: Kind::Other,
        reg: None,
        status: None,
        phandle: None,
        intc: None,
        ndev: None,
        irqs: None,
    };
}

/// The big parts are borrowed, so that building a parser doesn't copy them around the stack.
/// TODO: idk if this is super sustainable long term. Need to either raise the stack size
/// or be smarter with our stack allocations, because right now we don't have much headroom.
struct Parser<'p, 'a> {
    structure: &'a [u8],
    strings: &'a [u8],
    pos: usize,
    stack: &'p mut [Node<'a>; MAX_DEPTH],
    depth: usize,
    /// Phandle of the `CpuIntc` of each hart in `info.harts`.
    intcs: [Option<u32>; MAX_CPUS],
    /// The first PLIC node in the tree.
    plic: Option<Node<'a>>,
    info: &'p mut Info<'a>,
}

/// Parses a flattened device tree passed by the SBI in `a1`.
///
/// # Safety
/// `addr` must point to a valid, mapped FDT blob that lives as long as the
/// returned references are used.
pub unsafe fn parse<'a>(addr: usize) -> Result<Info<'a>, Error> {
    if addr == 0 {
        return Err(Error::Null);
    }

    let base = addr as *const u8;
    let header = unsafe { read_header(base)? };
    let blob = unsafe { slice::from_raw_parts(base, header.total) };
    let mut info = Info::empty(blob, header.boot_cpuid);

    parse_reserve(blob, header.reserve_off, &mut info)?;

    let structure = block(blob, header.struct_off, header.struct_len)?;
    let strings = block(blob, header.strings_off, header.strings_len)?;

    Parser {
        structure,
        strings,
        pos: 0,
        stack: &mut [Node::EMPTY; MAX_DEPTH],
        depth: 0,
        intcs: [None; MAX_CPUS],
        plic: None,
        info: &mut info,
    }
    .parse()?;

    Ok(info)
}

unsafe fn read_header(base: *const u8) -> Result<Header, Error> {
    let magic = unsafe { read_be32(base, 0) };
    if magic != FDT_MAGIC {
        return Err(Error::BadMagic(magic));
    }

    let total = unsafe { read_be32(base, 4) } as usize;
    if total < HEADER_LEN {
        return Err(Error::BadHeader);
    }

    let version = unsafe { read_be32(base, 20) };
    if version < MIN_VERSION {
        return Err(Error::BadVersion(version));
    }

    let header = Header {
        total,
        struct_off: unsafe { read_be32(base, 8) } as usize,
        strings_off: unsafe { read_be32(base, 12) } as usize,
        reserve_off: unsafe { read_be32(base, 16) } as usize,
        boot_cpuid: unsafe { read_be32(base, 28) },
        strings_len: unsafe { read_be32(base, 32) } as usize,
        struct_len: unsafe { read_be32(base, 36) } as usize,
    };

    block_bounds(header.struct_off, header.struct_len, total)?;
    block_bounds(header.strings_off, header.strings_len, total)?;

    if header.reserve_off >= total {
        return Err(Error::BadHeader);
    }

    Ok(header)
}

const unsafe fn read_be32(base: *const u8, off: usize) -> u32 {
    unsafe { u32::from_be(ptr::read_unaligned(base.add(off).cast::<u32>())) }
}

fn parse_reserve<'a>(blob: &[u8], mut off: usize, info: &mut Info<'a>) -> Result<(), Error> {
    loop {
        if off.checked_add(16).is_none_or(|end| end > blob.len()) {
            return Err(Error::BadReserve);
        }

        let base = be64(blob, off)?;
        let size = be64(blob, off + 8)?;
        off += 16;

        if base == 0 && size == 0 {
            return Ok(());
        }

        if size != 0 {
            info.push_memreserve(Range { base, size })?;
        }
    }
}

impl<'a> Parser<'_, 'a> {
    fn parse(mut self) -> Result<(), Error> {
        while self.pos < self.structure.len() {
            match self.take_be32()? {
                FDT_BEGIN_NODE => self.begin_node()?,
                FDT_END_NODE => self.end_node()?,
                FDT_PROP => self.prop()?,
                FDT_NOP => {}
                FDT_END => {
                    if self.depth != 0 {
                        return Err(Error::BadStruct);
                    }

                    return self.parse_plic();
                }
                token => return Err(Error::BadToken(token)),
            }
        }

        Err(Error::BadStruct)
    }

    fn begin_node(&mut self) -> Result<(), Error> {
        if self.depth == self.stack.len() {
            return Err(Error::TooDeep);
        }

        let start = self.pos;
        let len = self.structure[start..]
            .iter()
            .position(|&byte| byte == 0)
            .ok_or(Error::BadStruct)?;
        let end = start + len;
        let name = str::from_utf8(&self.structure[start..end]).map_err(|_| Error::BadString)?;
        self.pos = align4(end + 1)?;

        let (parent_addr, parent_size) = match self.depth {
            0 => (DEFAULT_ADDR_CELLS, DEFAULT_SIZE_CELLS),
            depth => {
                let parent = self.stack[depth - 1];
                (parent.addr_cells, parent.size_cells)
            }
        };

        self.stack[self.depth] = Node {
            name,
            parent_addr,
            parent_size,
            kind: match self.depth {
                // Firmware describes the memory it keeps for itself here.
                2 if self.stack[1].name == "reserved-memory" => Kind::Reserved,
                _ => kind_from_name(name),
            },
            ..Node::EMPTY
        };
        self.depth += 1;
        Ok(())
    }

    fn end_node(&mut self) -> Result<(), Error> {
        if self.depth == 0 {
            return Err(Error::BadStruct);
        }

        self.depth -= 1;
        let node = self.stack[self.depth];
        if !enabled(node.status) {
            return Ok(());
        }

        match node.kind {
            Kind::Memory => self.parse_mem(node, Info::push_mem),
            Kind::Reserved => self.parse_mem(node, Info::push_memreserve),
            Kind::Cpu => self.parse_cpu(node),
            Kind::CpuIntc => {
                // The parent is the hart this controller belongs to.
                if let Some(cpu) = self.stack[..self.depth].last_mut() {
                    cpu.intc = node.phandle;
                }
                Ok(())
            }
            Kind::Plic => {
                // Parsed this last because the harts it refers to can come later
                self.plic.get_or_insert(node);
                Ok(())
            }
            Kind::Other => Ok(()),
        }
    }

    fn prop(&mut self) -> Result<(), Error> {
        if self.depth == 0 {
            return Err(Error::BadStruct);
        }

        let len = self.take_be32()? as usize;
        let name_off = self.take_be32()? as usize;
        let start = self.pos;
        let end = start.checked_add(len).ok_or(Error::BadStruct)?;
        if end > self.structure.len() {
            return Err(Error::BadStruct);
        }

        let value = &self.structure[start..end];
        self.pos = align4(end)?;

        let name = str_at(self.strings, name_off)?;
        let is_root = self.depth == 1 && self.stack[0].name.is_empty();
        let in_cpus = self.depth >= 2 && self.stack[1].name == "cpus";
        let node = &mut self.stack[self.depth - 1];

        match name {
            "#address-cells" => node.addr_cells = one_cell(value)? as usize,
            "#size-cells" => node.size_cells = one_cell(value)? as usize,
            "compatible" => {
                if has_str(value, "riscv,cpu-intc") {
                    node.kind = Kind::CpuIntc;
                } else if has_str(value, "sifive,plic-1.0.0") || has_str(value, "riscv,plic0") {
                    node.kind = Kind::Plic;
                }
            }
            "device_type" => match first_str(value)? {
                Some("memory") => node.kind = Kind::Memory,
                Some("cpu") => node.kind = Kind::Cpu,
                _ => {}
            },
            "model" if is_root => self.info.model = first_str(value)?,
            // Set once on `/cpus`, or on each hart with the same value.
            "timebase-frequency" if in_cpus => {
                self.info.timebase_freq = Some(match value.len() {
                    4 => u64::from(be32(value, 0)?),
                    8 => be64(value, 0)?,
                    _ => return Err(Error::BadCells),
                });
            }
            "reg" => node.reg = Some(value),
            "status" => node.status = first_str(value)?,
            "phandle" => node.phandle = Some(one_cell(value)?),
            "riscv,ndev" => node.ndev = Some(one_cell(value)?),
            "interrupts-extended" => node.irqs = Some(value),
            _ => {}
        }

        Ok(())
    }

    fn parse_mem(
        &mut self,
        node: Node<'a>,
        push: fn(&mut Info<'a>, Range) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some(reg) = node.reg else {
            return Ok(());
        };

        if node.parent_size == 0 {
            return Err(Error::BadCells);
        }

        let mut off = 0;
        while off < reg.len() {
            let base = read_cells(reg, &mut off, node.parent_addr)?;
            let size = read_cells(reg, &mut off, node.parent_size)?;
            if size != 0 {
                push(self.info, Range { base, size })?;
            }
        }

        Ok(())
    }

    fn parse_cpu(&mut self, node: Node<'a>) -> Result<(), Error> {
        let Some(reg) = node.reg else {
            return Ok(());
        };

        if node.parent_addr == 0 {
            return Err(Error::BadCells);
        }

        let mut off = 0;
        while off < reg.len() {
            let hart = read_cells(reg, &mut off, node.parent_addr)?;
            let _ = read_cells(reg, &mut off, node.parent_size)?;

            let hart = usize::try_from(hart).map_err(|_| Error::HartTooLarge)?;
            let idx = self.info.push_hart(hart)?;
            self.intcs[idx] = node.intc;
        }

        Ok(())
    }

    fn parse_plic(&mut self) -> Result<(), Error> {
        let Some(node) = self.plic else {
            return Ok(());
        };
        let (Some(reg), Some(sources), Some(irqs)) = (node.reg, node.ndev, node.irqs) else {
            return Err(Error::BadPlic);
        };

        let mut off = 0;
        let base = read_cells(reg, &mut off, node.parent_addr)?;
        let size = read_cells(reg, &mut off, node.parent_size)?;
        self.info.plic = Some(Plic {
            reg: Range { base, size },
            sources,
        });

        // the phandle of a hart's interrupt controller, then the interrupt the context raises on that hart.
        let (entries, rest) = irqs.as_chunks::<8>();
        if !rest.is_empty() {
            return Err(Error::BadPlic);
        }

        for (id, entry) in entries.iter().enumerate() {
            let phandle = be32(entry, 0)?;
            let irq = be32(entry, 4)?;
            // The other contexts interrupt machine mode or aren't wired up.
            if irq as usize != trap::S_EXTERNAL {
                continue;
            }

            // Disabled harts are left out of `intcs`.
            if let Some(idx) = self.intcs.iter().position(|&intc| intc == Some(phandle)) {
                let id = u32::try_from(id).map_err(|_| Error::BadPlic)?;
                self.info.plic_contexts[idx] = Some(id);
            }
        }

        Ok(())
    }

    fn take_be32(&mut self) -> Result<u32, Error> {
        let value = be32(self.structure, self.pos)?;
        self.pos += 4;
        Ok(value)
    }
}

fn enabled(status: Option<&str>) -> bool {
    !matches!(status, Some("disabled"))
}

fn kind_from_name(name: &str) -> Kind {
    match base_name(name) {
        "memory" => Kind::Memory,
        "cpu" => Kind::Cpu,
        _ => Kind::Other,
    }
}

fn base_name(name: &str) -> &str {
    name.as_bytes()
        .iter()
        .position(|&byte| byte == b'@')
        .map_or(name, |at| &name[..at])
}

fn one_cell(value: &[u8]) -> Result<u32, Error> {
    if value.len() != 4 {
        return Err(Error::BadCells);
    }

    be32(value, 0)
}

/// Returns `true` if the string list `value` has the entry `s`.
fn has_str(value: &[u8], s: &str) -> bool {
    value
        .split(|&byte| byte == 0)
        .any(|entry| entry == s.as_bytes())
}

fn read_cells(buf: &[u8], off: &mut usize, cells: usize) -> Result<u64, Error> {
    if cells > 2 {
        return Err(Error::BadCells);
    }

    let mut value = 0;
    for _ in 0..cells {
        value = (value << 32) | u64::from(be32(buf, *off)?);
        *off += 4;
    }

    Ok(value)
}

fn first_str(value: &[u8]) -> Result<Option<&str>, Error> {
    if value.is_empty() {
        return Ok(None);
    }

    let end = value
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(value.len());

    str::from_utf8(&value[..end])
        .map(Some)
        .map_err(|_| Error::BadString)
}

fn str_at(strings: &[u8], off: usize) -> Result<&str, Error> {
    if off >= strings.len() {
        return Err(Error::BadString);
    }

    let end = strings[off..]
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(Error::BadString)?
        + off;

    str::from_utf8(&strings[off..end]).map_err(|_| Error::BadString)
}

fn block(blob: &[u8], off: usize, len: usize) -> Result<&[u8], Error> {
    let end = block_bounds(off, len, blob.len())?;
    Ok(&blob[off..end])
}

fn block_bounds(off: usize, len: usize, total: usize) -> Result<usize, Error> {
    let end = off.checked_add(len).ok_or(Error::BadHeader)?;
    if end > total {
        return Err(Error::BadHeader);
    }

    Ok(end)
}

fn align4(value: usize) -> Result<usize, Error> {
    value
        .checked_add(3)
        .map(|value| value & !3)
        .ok_or(Error::BadStruct)
}

fn be32(buf: &[u8], off: usize) -> Result<u32, Error> {
    if off.checked_add(4).is_none_or(|end| end > buf.len()) {
        return Err(Error::BadStruct);
    }

    Ok(u32::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
    ]))
}

fn be64(buf: &[u8], off: usize) -> Result<u64, Error> {
    if off.checked_add(8).is_none_or(|end| end > buf.len()) {
        return Err(Error::BadStruct);
    }

    Ok(u64::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ]))
}
