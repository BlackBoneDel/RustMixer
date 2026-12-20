//! Benchmark of the audio hot path: the per-buffer state read/write pattern.
//!
//! 480 frames per buffer (10 ms at 48 kHz, §0.4). Run with
//! `cargo bench --package rm-audio`.

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use rm_audio::{BusKind, ChannelProfile, ChannelState, SessionGuid, SessionId};
use std::hint::black_box;

/// Frames per internal buffer (10 ms at 48 kHz).
const BUFFER_FRAMES: u32 = 480;

/// Interleaved channels.
const CHANNELS: usize = 2;

/// Exercises the atomic fader read on every frame of a buffer, which is the
/// per-frame work the engine does for one channel (the real loop performs one
/// `Acquire` load per frame, not per sample).
fn bench_fader_reads(c: &mut Criterion) {
    let mut group = c.benchmark_group("rm_audio/hot_path");
    group.throughput(Throughput::Elements(u64::from(BUFFER_FRAMES)));

    let state = ChannelState::new(
        SessionId::from_guid_str("bench-session"),
        SessionGuid("bench-session".to_owned()),
        0,
        "bench",
        "bench.exe",
        BusKind::Monitor,
    );

    group.bench_function("fader_read_acquire_480_frames", |b| {
        b.iter(|| {
            let mut acc = 0.0_f32;
            for _ in 0..BUFFER_FRAMES {
                acc += state.read_fader();
            }
            black_box(acc)
        });
    });

    group.bench_function("fader_write_release", |b| {
        b.iter_batched(
            || 0.5_f32,
            |v| state.write_fader(black_box(v)),
            BatchSize::SmallInput,
        );
    });

    group.bench_function("apply_profile", |b| {
        let profile = ChannelProfile::for_session(state.session_guid.clone());
        b.iter(|| black_box(state.apply_profile(black_box(&profile))));
    });

    group.finish();
}

/// Exercises the PCM buffer shaping a single 10 ms stereo block performs:
/// a zeroed 480-frame interleaved buffer (960 `f32` samples).
fn bench_buffer_clear(c: &mut Criterion) {
    let mut group = c.benchmark_group("rm_audio/hot_path");
    group.throughput(Throughput::Elements(
        (BUFFER_FRAMES as usize * CHANNELS) as u64,
    ));

    let mut buffer = vec![0.25_f32; BUFFER_FRAMES as usize * CHANNELS];
    group.bench_function("buffer_clear_480x2", |b| {
        b.iter(|| {
            buffer.fill(0.0);
            black_box(&buffer);
        });
    });
    group.finish();
}

criterion_group!(benches, bench_fader_reads, bench_buffer_clear);
criterion_main!(benches);
