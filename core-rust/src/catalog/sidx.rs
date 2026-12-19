//! Parseo del índice `sidx` de un fMP4: la misma lista VOD por rangos de bytes
//! que generan los clientes nativos en el dispositivo, aquí en el servidor,
//! para que `AVPlayer` consuma el audio por HLS nativo sin loader propio.

/// Un fragmento referenciado por el índice, en bytes del mismo fichero.
pub struct Segment {
    pub offset: u64,
    pub size: u32,
    pub duration: f64,
}
pub struct Index {
    pub init_length: u64,
    pub segments: Vec<Segment>,
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|v| u32::from_be_bytes(v.try_into().unwrap()))
}
fn be64(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8)
        .map(|v| u64::from_be_bytes(v.try_into().unwrap()))
}

/// Lee los tipos de caja en línea desde `start` hasta dar con `sidx`. Devuelve
/// el offset de la caja y su tamaño total. `None` si el prefijo no llega.
fn locate_sidx(prefix: &[u8], start: usize) -> Option<(usize, u64)> {
    let mut at = start;
    loop {
        if at + 8 > prefix.len() {
            return None;
        }
        let size = be32(prefix, at)? as u64;
        let kind = &prefix[at + 4..at + 8];
        let (header, total) = if size == 1 {
            (16usize, be64(prefix, at + 8)?)
        } else if size == 0 {
            (8, (prefix.len() - at) as u64)
        } else {
            (8, size)
        };
        let _ = header;
        if total == 0 || at + total as usize > prefix.len() {
            return None;
        }
        if kind == b"sidx" {
            return Some((at, total));
        }
        at += total as usize;
    }
}

/// Índice del prefijo del fichero (64 KB alcanzan de sobra para pistas de
/// horas). El init es todo lo anterior al primer fragmento referenciado; las
/// duraciones van en el `timescale` propio del `sidx`.
pub fn parse(prefix: &[u8]) -> Option<Index> {
    let (at, total) = locate_sidx(prefix, 0)?;
    let b = prefix;
    let version = *b.get(at + 8)?;
    let base = at + 12; // version(1) + flags(3): el cuerpo del fullbox
    let timescale = be32(b, base + 4)? as f64; // tras reference_ID
    if timescale == 0.0 {
        return None;
    }
    let (first_offset_at, width) = if version == 0 {
        (base + 12, 4usize) // ept u32 + first_offset u32
    } else {
        (base + 16, 8usize) // ept u64 + first_offset u64
    };
    let first_offset = if version == 0 {
        u32::from_be_bytes(
            b.get(first_offset_at..first_offset_at + 4)?
                .try_into()
                .unwrap(),
        ) as u64
    } else {
        be64(b, first_offset_at)?
    };
    let count_at = first_offset_at + width + 2; // reserved u16 + reference_count u16
    let count = u16::from_be_bytes(b.get(count_at..count_at + 2)?.try_into().unwrap()) as usize;
    if count == 0 || count > 100_000 {
        return None;
    }
    let mut segments = Vec::with_capacity(count);
    let mut offset = at as u64 + total + first_offset;
    let mut at_ref = count_at + 2;
    for _ in 0..count {
        if at_ref + 12 > b.len() {
            return None;
        }
        let size = be32(b, at_ref)? & 0x7fff_ffff;
        let dur = be32(b, at_ref + 4)?;
        segments.push(Segment {
            offset,
            size,
            duration: dur as f64 / timescale,
        });
        offset += size as u64;
        at_ref += 12;
    }
    Some(Index {
        init_length: at as u64 + total + first_offset,
        segments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// El layout del `sidx` (versión 0): version+flags, reference_ID,
    /// timescale, earliest_presentation_time, first_offset, reserved, count y
    /// una referencia de 12 bytes por fragmento.
    #[test]
    fn parses_a_real_sidx() {
        let mut b = Vec::new();
        b.extend_from_slice(&[0, 0, 0, 8, b'f', b't', b'y', b'p']); // caja de relleno (ftyp)
        let sidx = {
            let mut v = vec![0u8; 8 + 4 + 4 + 4 + 4 + 4 + 4 + 4 + 3 * 12];
            v[4..8].copy_from_slice(b"sidx");
            v[8] = 0; // versión 0
            let base = 12;
            v[base..base + 4].copy_from_slice(&7u32.to_be_bytes()); // reference_ID
            v[base + 4..base + 8].copy_from_slice(&48000u32.to_be_bytes()); // timescale
            v[base + 8..base + 12].copy_from_slice(&0u32.to_be_bytes()); // ept
            v[base + 12..base + 16].copy_from_slice(&0u32.to_be_bytes()); // first_offset
            v[base + 18..base + 20].copy_from_slice(&2u16.to_be_bytes()); // count
            let refs: [(u32, u32); 2] = [(5000, 48000), (7000, 24000)];
            for (i, (size, dur)) in refs.iter().enumerate() {
                let at = base + 20 + i * 12;
                v[at..at + 4].copy_from_slice(&size.to_be_bytes());
                v[at + 4..at + 8].copy_from_slice(&dur.to_be_bytes());
            }
            let len = v.len() as u32;
            v[0..4].copy_from_slice(&len.to_be_bytes());
            v
        };
        b.extend_from_slice(&sidx);
        b.extend_from_slice(&[0u8; 10]); // el init termina en first_offset
        b.extend_from_slice(&[1u8; 5000]);
        b.extend_from_slice(&[2u8; 7000]);
        let index = parse(&b).expect("índice");
        assert_eq!(index.init_length, 8 + sidx.len() as u64);
        assert_eq!(index.segments.len(), 2);
        assert_eq!(index.segments[0].offset, index.init_length);
        assert_eq!(index.segments[0].size, 5000);
        assert!((index.segments[0].duration - 1.0).abs() < 1e-9);
        assert_eq!(index.segments[1].offset, index.init_length + 5000);
        assert!((index.segments[1].duration - 0.5).abs() < 1e-9);
    }

    #[test]
    fn rejects_a_prefix_without_sidx() {
        assert!(parse(&[0u8; 64]).is_none());
        assert!(parse(&[]).is_none());
    }
}
