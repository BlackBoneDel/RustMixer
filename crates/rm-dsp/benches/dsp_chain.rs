//! Benchmark of the DSP chain (gain stage in Product 1, full chain in
//! Product 2) on a 480-frame block.
//!
//! 480 frames is one internal buffer (10 ms at 48 kHz, see §0.4).
//! Run with `cargo bench --package rm-dsp`.

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rm_dsp::{DspChain, DspConfig, EqBand, EqFilterType, Gain};
use std::hint::black_box;

/// Sample rate of the internal audio format.
const SAMPLE_RATE_HZ: u32 = 48_000;

/// Frames per internal buffer (10 ms at 48 kHz).
const BUFFER_FRAMES: usize = 480;

/// Interleaved channels.
const CHANNELS: usize = 2;

/// Exercises the gain stage over one 10 ms stereo buffer.
fn bench_gain_stage(c: &mut Criterion) {
    let mut group = c.benchmark_group("rm_dsp/gain");
    group.throughput(Throughput::Elements((BUFFER_FRAMES * CHANNELS) as u64));

    let cfg = DspConfig::default();
    let mut gain = match Gain::from_config(&cfg, SAMPLE_RATE_HZ) {
        Ok(g) => g,
        Err(_) => return,
    };
    let mut buffer = vec![0.25_f32; BUFFER_FRAMES * CHANNELS];

    group.bench_with_input(BenchmarkId::new("unity", BUFFER_FRAMES), &(), |b, ()| {
        b.iter(|| {
            gain.process_interleaved(black_box(&mut buffer));
        });
    });

    group.finish();
}

/// Exercises the full Product 2 chain over one 10 ms stereo buffer.
fn bench_full_chain(c: &mut Criterion) {
    let mut group = c.benchmark_group("rm_dsp/chain");
    group.throughput(Throughput::Elements((BUFFER_FRAMES * CHANNELS) as u64));

    let mut cfg = DspConfig::default();
    cfg.gain_db = 3.0;
    cfg.limiter_enabled = true;
    cfg.gate_enabled = true;
    cfg.comp_enabled = true;
    cfg.eq_enabled = true;
    cfg.eq_bands[2] = EqBand {
        filter_type: EqFilterType::Peak,
        freq_hz: 1_000.0,
        gain_db: 4.0,
        q: 1.0,
        enabled: true,
    };
    cfg.deesser_enabled = true;
    let mut chain = match DspChain::from_config(&cfg, SAMPLE_RATE_HZ) {
        Ok(chain) => chain,
        Err(_) => return,
    };
    let mut buffer = vec![0.25_f32; BUFFER_FRAMES * CHANNELS];

    group.bench_with_input(
        BenchmarkId::new("all_stages", BUFFER_FRAMES),
        &(),
        |b, ()| {
            b.iter(|| {
                chain.process_interleaved(black_box(&mut buffer), false);
            });
        },
    );

    group.finish();
}

criterion_group!(benches, bench_gain_stage, bench_full_chain);
criterion_main!(benches);
