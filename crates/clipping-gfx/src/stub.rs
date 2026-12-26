//! Fuori da Windows non c'è compositor: serve solo a compilare e testare
//! il resto su Linux.

use anyhow::{Result, bail};

use crate::DrawLayer;

pub struct Compositor;

impl Compositor {
    pub fn create(_canvas: (u32, u32), _out: (u32, u32)) -> Result<Compositor> {
        bail!("compositor disponibile solo su Windows")
    }

    pub fn set_out(&mut self, _out: (u32, u32)) -> Result<()> {
        Ok(())
    }

    pub fn out_size(&self) -> (u32, u32) {
        (0, 0)
    }

    pub fn upload(&mut self, _slot: u64, _w: u32, _h: u32, _bgra: &[u8]) -> Result<()> {
        Ok(())
    }

    pub fn release(&mut self, _slot: u64) {}

    pub fn retain(&mut self, _keep: impl Fn(u64) -> bool) {}

    pub fn draw(&mut self, _layers: &[DrawLayer]) -> Result<()> {
        Ok(())
    }

    pub fn has_lut(&self, _key: u64) -> bool {
        false
    }

    pub fn load_lut(
        &mut self,
        _key: u64,
        _size: u32,
        _domain: ([f32; 3], [f32; 3]),
        _data: &[[f32; 3]],
    ) -> Result<()> {
        Ok(())
    }

    pub fn read_bgra(&mut self, _out: &mut Vec<u8>) -> Result<()> {
        Ok(())
    }
}
