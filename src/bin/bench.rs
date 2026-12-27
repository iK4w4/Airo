// The benchmark pulls in the pure core directly; it does not use
// every helper, so the unused warnings are expected here.
#![allow(dead_code)]

//! Benchmarks for the pure hot paths, runnable on any host:
//! `cargo run --release --bin bench`.
//!
//! Everything here is the logic the packet engine and the UI
//! run per packet or per paint, so a regression shows up as a
//! number, not as a feeling.

use std::hint::black_box;
use std::time::Instant;

use crate::core::pkt;
use crate::core::settings::SortKey;
use crate::core::shape::{split_budget, Pacer};
use crate::core::usage::Usage;
use crate::model::AppRow;

#[path = "../core/mod.rs"]
mod core;
#[path = "../model.rs"]
mod model;

fn bench<F: FnMut()>(name: &str, iters: u32, mut f: F) {
    // Warm up so the allocator and caches settle.
    for _ in 0..iters / 10 + 1 {
        f();
    }
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    let dt = t0.elapsed();
    let ns = dt.as_nanos() as f64 / iters as f64;
    println!(
        "{name:<44} {ns:>10.1} ns/op   ({iters} iters, {:.1} ms total)",
        dt.as_secs_f64() * 1000.0
    );
}

fn tcp_packet(payload: usize) -> Vec<u8> {
    let total = 40 + payload;
    let mut p = vec![0u8; total];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    p[9] = 6;
    p[12..16].copy_from_slice(&[10, 0, 0, 2]);
    p[16..20].copy_from_slice(&[93, 184, 216, 34]);
    p[20..22].copy_from_slice(&1234u16.to_be_bytes());
    p[22..24].copy_from_slice(&443u16.to_be_bytes());
    p[32] = 0x50;
    p[33] = 0x10;
    p
}

fn main() {
    println!("Airo pure-logic benchmarks\n");

    let pkt = tcp_packet(1400);
    bench("pkt::parse (IPv4 TCP, 1440 B)", 2_000_000, || {
        black_box(pkt::parse(black_box(&pkt)));
    });

    let mut pkt6 = vec![0u8; 40 + 20 + 1400];
    pkt6[0] = 0x60;
    pkt6[4..6].copy_from_slice(&(20 + 1400u16).to_be_bytes());
    pkt6[6] = 6;
    pkt6[48] = 0x50;
    bench("pkt::parse (IPv6 TCP, 1460 B)", 2_000_000, || {
        black_box(pkt::parse(black_box(&pkt6)));
    });

    let mut marked = tcp_packet(1400);
    let info = pkt::parse(&marked).unwrap();
    bench("pkt::mark_ef (IPv4 checksum fix)", 2_000_000, || {
        pkt::mark_ef(black_box(&mut marked), &info);
    });

    bench("Pacer::delay (100 KB/s, 1500 B)", 2_000_000, || {
        let mut p = Pacer::new(100_000);
        black_box(p.delay(black_box(1_000_000_000), 1500));
    });

    let demands: Vec<u64> = (0..24).map(|i| (i as u64 + 1) * 4000).collect();
    bench("split_budget (24 apps, 250 KB/s)", 200_000, || {
        black_box(split_budget(black_box(&demands), 250_000));
    });

    let apps: Vec<AppRow> = (0..500)
        .map(|i| AppRow {
            path: format!("c:\\app{i}.exe"),
            name: format!("app{i}.exe"),
            down: (i as f64 * 37.0) % 100_000.0,
            up: (i as f64 * 11.0) % 50_000.0,
            session_down: i as u64 * 1000,
            session_up: i as u64 * 500,
            links: 1,
            mode: crate::core::settings::Mode::Free,
            blocked: false,
            block_live: true,
            manual_mode: crate::core::settings::Mode::Free,
            limit_kb: 100,
            running: true,
            focus_share: None,
            long_hist: std::sync::Arc::default(),
            scheduled: None,
            autoboosted: false,
        })
        .collect();
    // The Apps list held still under the pointer: 500 rows
    // put back into the remembered order, every repaint.
    let frozen: Vec<String> = apps.iter().map(|a| a.path.clone()).collect();
    let reversed: Vec<&AppRow> = apps.iter().rev().collect();
    bench("hold_order (500 rows, reversed)", 2_000, || {
        let mut rows = reversed.clone();
        crate::model::hold_order(&mut rows, &frozen, |a| &a.path);
        black_box(rows);
    });

    bench("sort 500 AppRows by total speed", 2_000, || {
        let mut v = apps.clone();
        v.sort_by(|a, b| AppRow::order(a, b, SortKey::Total, true));
        black_box(v);
    });

    let mut u = Usage::default();
    for d in 0..30u32 {
        for i in 0..40 {
            u.add(
                d,
                &format!("c:\\app{i}.exe"),
                &format!("app{i}.exe"),
                1_000_000,
                200_000,
            );
        }
    }
    // add() runs per pid per tick: measure it in place, not on a
    // clone (cloning 1200 rows is not what the sampler does).
    bench("usage::add (existing app, in place)", 2_000_000, || {
        u.add(29, "c:\\app7.exe", "app7.exe", 1000, 100);
    });
    bench("usage::add (new app, in place)", 200_000, || {
        u.add(29, "c:\\new.exe", "new.exe", 1000, 100);
    });
    // The 0.2.0 add(): two linear scans with string compares, no
    // clone in the loop (the scan is what the sampler paid).
    bench(
        "usage::add, 0.2.0 linear scan (for reference)",
        200_000,
        || {
            let day = 29u32;
            let path = "c:\\app7.exe";
            let di = u.days.iter().position(|d| d.day == day).unwrap();
            let ai = u.days[di].apps.iter().position(|a| a.path == path).unwrap();
            black_box((di, ai));
        },
    );
    bench("usage::export_csv (30 days x 40 apps)", 500, || {
        black_box(crate::core::usage::export_csv(black_box(&u)));
    });
}
