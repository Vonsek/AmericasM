//! Loose GTA V metadata (0DRP v121). Follow root arrays, never scan dead records.
use crate::rsc7::{Resource, Result, bytes, half, pointer, word};

#[derive(Default)]
pub struct Map {
    pub entities: Vec<(u32, [f32; 3])>,
    pub interiors: usize,
    pub grass: Vec<(u32, usize, [f32; 3], [f32; 3])>,
    pub generators: Vec<(u32, [f32; 3])>,
    pub time_flags: Vec<(u32, u32)>,
    pub definitions: Vec<(u32, u32, u32, u32)>,
}

struct Blocks<'a>(Vec<(u32, &'a [u8])>);

impl<'a> Blocks<'a> {
    fn resolve(&self, id: usize) -> Result<(u32, &'a [u8])> {
        // Low twelve bits select a 1-based block. Upper bits give a byte offset.
        let index = (id & 4095).checked_sub(1).ok_or("null metadata block")?;
        let (kind, block) = self.0.get(index).ok_or("bad metadata index")?;
        Ok((*kind, block.get(id >> 12..).ok_or("bad metadata offset")?))
    }

    fn array(
        &self,
        owner: &[u8],
        at: usize,
        kind: u32,
        stride: usize,
    ) -> Result<std::slice::ChunksExact<'a, u8>> {
        let n = half(owner, at + 8)?;
        if n == 0 {
            return Ok([].chunks_exact(stride));
        }
        let (actual, block) = self.resolve(pointer(owner, at)?)?;
        if actual != kind {
            return Err(format!("expected array {kind:#x}, found {actual:#x}"));
        }
        Ok(block
            .get(..n * stride)
            .ok_or("short metadata array")?
            .chunks_exact(stride))
    }
}

fn xyz(row: &[u8], at: usize) -> Result<[f32; 3]> {
    let mut point = [0.; 3];
    for (i, v) in point.iter_mut().enumerate() {
        *v = f32::from_le_bytes(bytes(row, at + i * 4)?);
        if !v.is_finite() {
            return Err("non-finite coordinate".into());
        }
    }
    Ok(point)
}

pub fn parse(resource: &Resource, types: bool) -> Result<Map> {
    let header = resource.segment(0x50000000, 80)?;
    if word(header, 16)? != 0x50524430 || half(header, 20)? != 121 {
        return Err("expected 0DRP v121".into());
    }
    let table = resource.segment(pointer(header, 48)?, 16 * half(header, 76)?)?;
    let mut blocks = Blocks(Vec::new());
    for block in table.chunks_exact(16) {
        blocks.0.push((
            word(block, 0)?,
            resource.segment(pointer(block, 8)?, word(block, 4)? as usize)?,
        ));
    }
    let (kind, root) = blocks.resolve(word(header, 28)? as usize)?;
    if kind != if types { 0xd98bb561 } else { 0xd3593fa6 } {
        return Err("wrong metadata root".into());
    }
    let mut map = Map::default();
    for entry in blocks.array(root, if types { 24 } else { 96 }, 7, 8)? {
        let (class, row) = blocks.resolve(pointer(entry, 0)?)?;
        match (types, class) {
            (true, 0x82d6fc83 | 0x76b0c56c | 0x10506455) => {
                let name = word(row, 88)?;
                if class == 0x76b0c56c {
                    // CTimeArchetypeDef extends the base archetype at +0x90.
                    map.time_flags.push((name, word(row, 144)?));
                }
                map.definitions
                    .push((name, word(row, 108)?, word(row, 112)?, word(row, 100)?));
            }
            (false, 0xce501483 | 0x09cc28be) => {
                map.entities.push((word(row, 8)?, xyz(row, 32)?));
                map.interiors += usize::from(class == 0x09cc28be);
            }
            _ => return Err(format!("unknown metadata class {class:#x}")),
        }
    }
    if !types {
        for batch in blocks.array(root, 0xd0, 0x7c475b5d, 96)? {
            let instances = blocks.array(batch, 72, 0xed86f522, 16)?;
            map.grass.push((
                word(batch, 48)?,
                instances.len(),
                xyz(batch, 0)?,
                xyz(batch, 16)?,
            ));
        }
        for generator in blocks.array(root, 0xf0, 0x6ee83bdf, 80)? {
            map.generators
                .push((word(generator, 44)?, xyz(generator, 16)?));
        }
    }
    Ok(map)
}
