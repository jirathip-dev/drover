use std::sync::LazyLock;

const SPARE_BLOCKS: usize = 1024;
const MIN_BLOCK_BYTES: usize = 64;
const MAX_BITS: usize = 15;
const END_OF_BLOCK: usize = 256;
const LENGTHS: [(usize, u32); 29] = [
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (8, 0),
    (9, 0),
    (10, 0),
    (11, 1),
    (13, 1),
    (15, 1),
    (17, 1),
    (19, 2),
    (23, 2),
    (27, 2),
    (31, 2),
    (35, 3),
    (43, 3),
    (51, 3),
    (59, 3),
    (67, 4),
    (83, 4),
    (99, 4),
    (115, 4),
    (131, 5),
    (163, 5),
    (195, 5),
    (227, 5),
    (258, 0),
];
const CODE_LENGTH_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

struct Bits<'a> {
    bytes: &'a [u8],
    held: u8,
    left: u32,
}

impl<'a> Bits<'a> {
    fn bit(&mut self) -> Option<usize> {
        if self.left == 0 {
            let (first, rest) = self.bytes.split_first()?;
            (self.held, self.bytes, self.left) = (*first, rest, 8);
        }
        let bit = self.held & 1;
        self.held >>= 1;
        self.left -= 1;
        Some(usize::from(bit))
    }

    fn take(&mut self, count: u32) -> Option<usize> {
        (0..count).try_fold(0, |value, at| Some(value | (self.bit()? << at)))
    }

    fn stored(&mut self) -> Option<&'a [u8]> {
        self.left = 0;
        let (head, rest) = self.bytes.split_first_chunk::<4>()?;
        let [a, b, c, d] = *head;
        let len = u16::from_le_bytes([a, b]);
        if len != !u16::from_le_bytes([c, d]) {
            return None;
        }
        let (data, rest) = rest.split_at_checked(usize::from(len))?;
        self.bytes = rest;
        Some(data)
    }
}

struct Codes {
    counts: [usize; MAX_BITS + 1],
    symbols: Vec<usize>,
}

impl Codes {
    fn new(lengths: &[usize]) -> Option<Self> {
        let mut counts = [0; MAX_BITS + 1];
        let mut used: Vec<(usize, usize)> = lengths.iter().copied().zip(0..).filter(|(bits, _)| *bits > 0).collect();
        used.sort_unstable();
        for (bits, _) in &used {
            *counts.get_mut(*bits)? += 1;
        }
        let free = counts
            .iter()
            .skip(1)
            .try_fold(1usize, |free, count| (free * 2).checked_sub(*count))?;
        let symbols: Vec<usize> = used.into_iter().map(|(_, symbol)| symbol).collect();
        let single = symbols.len() <= 1;
        (free == 0 || single).then_some(Self { counts, symbols })
    }

    fn next(&self, bits: &mut Bits<'_>) -> Option<usize> {
        let (mut code, mut first, mut index) = (0, 0, 0);
        for count in self.counts.iter().skip(1) {
            code |= bits.bit()?;
            if code < first + count {
                return self.symbols.get(index + code.checked_sub(first)?).copied();
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

static FIXED: LazyLock<Option<(Codes, Codes)>> = LazyLock::new(|| {
    let literals: Vec<usize> = [(8, 144), (9, 112), (7, 24), (8, 8)]
        .into_iter()
        .flat_map(|(bits, times)| std::iter::repeat_n(bits, times))
        .collect();
    Some((Codes::new(&literals)?, Codes::new(&[5; 32])?))
});

fn dynamic(bits: &mut Bits<'_>) -> Option<(Codes, Codes)> {
    let literal_count = bits.take(5)? + 257;
    let distance_count = bits.take(5)? + 1;
    let used = bits.take(4)? + 4;
    let mut order = [0; 19];
    for place in CODE_LENGTH_ORDER.iter().take(used) {
        *order.get_mut(*place)? = bits.take(3)?;
    }
    let codes = Codes::new(&order)?;
    let total = literal_count + distance_count;
    let mut lengths: Vec<usize> = Vec::with_capacity(total);
    while lengths.len() < total {
        let (value, times) = match codes.next(bits)? {
            16 => (*lengths.last()?, 3 + bits.take(2)?),
            17 => (0, 3 + bits.take(3)?),
            18 => (0, 11 + bits.take(7)?),
            length => (length, 1),
        };
        lengths.extend(std::iter::repeat_n(value, times));
    }
    let (literals, distances) = lengths.split_at_checked(literal_count)?;
    let complete = lengths.len() == total && literals.get(END_OF_BLOCK).is_some_and(|l| *l > 0);
    complete.then_some((Codes::new(literals)?, Codes::new(distances)?))
}

fn distance(symbol: usize, bits: &mut Bits<'_>) -> Option<usize> {
    if symbol < 4 {
        return Some(symbol + 1);
    }
    let extra = u32::try_from(symbol / 2 - 1).ok().filter(|_| symbol < 30)?;
    Some(((2 + symbol % 2) << extra) + 1 + bits.take(extra)?)
}

fn block(bits: &mut Bits<'_>, (literals, distances): &(Codes, Codes), out: &mut Vec<u8>, size: usize) -> Option<()> {
    loop {
        let symbol = literals.next(bits)?;
        if symbol == END_OF_BLOCK {
            return Some(());
        }
        if let Ok(byte) = u8::try_from(symbol) {
            out.push(byte);
        } else {
            let (base, extra) = *LENGTHS.get(symbol.checked_sub(END_OF_BLOCK + 1)?)?;
            let length = base + bits.take(extra)?;
            let start = out.len().checked_sub(distance(distances.next(bits)?, bits)?)?;
            for at in start..start + length {
                out.push(*out.get(at)?);
            }
        }
        if out.len() > size {
            return None;
        }
    }
}

pub(super) fn inflate(packed: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut bits = Bits {
        bytes: packed,
        held: 0,
        left: 0,
    };
    let mut out = Vec::new();
    for _ in 0..SPARE_BLOCKS + size / MIN_BLOCK_BYTES {
        let last = bits.take(1)? == 1;
        match bits.take(2)? {
            0 => out.extend_from_slice(bits.stored()?),
            1 => block(&mut bits, FIXED.as_ref()?, &mut out, size)?,
            2 => {
                let codes = dynamic(&mut bits)?;
                block(&mut bits, &codes, &mut out, size)?;
            }
            _ => return None,
        }
        if out.len() > size {
            return None;
        }
        if last {
            return bits.bytes.is_empty().then_some(out);
        }
    }
    None
}
