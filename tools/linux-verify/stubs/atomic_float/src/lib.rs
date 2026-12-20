//! Minimal offline stand-in for `atomic_float` 0.1 (only `AtomicF32`).
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Debug, Default)]
pub struct AtomicF32 {
    bits: AtomicU32,
}

impl AtomicF32 {
    pub const fn new(v: f32) -> Self {
        Self { bits: AtomicU32::new(v.to_bits()) }
    }
    pub fn load(&self, order: Ordering) -> f32 {
        f32::from_bits(self.bits.load(order))
    }
    pub fn store(&self, v: f32, order: Ordering) {
        self.bits.store(v.to_bits(), order);
    }
    pub fn swap(&self, v: f32, order: Ordering) -> f32 {
        f32::from_bits(self.bits.swap(v.to_bits(), order))
    }
    pub fn get(&self) -> f32 {
        self.load(Ordering::SeqCst)
    }
    pub fn set(&self, v: f32) {
        self.store(v, Ordering::SeqCst);
    }
}

impl From<f32> for AtomicF32 {
    fn from(v: f32) -> Self { Self::new(v) }
}
