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

    // ---- Wave2 Lane F additions: the rest of the named hot
    // paths, at sizes a real install reaches. ----

    // Sampler tick: policy rebuild + compare, rate meters.
    {
        use crate::core::policy::build_modes;
        use crate::core::settings::Mode;
        use std::collections::HashMap;
        for n in [20usize, 100] {
            let modes: HashMap<String, Mode> = (0..n)
                .map(|i| {
                    (
                        format!("c:\\program files\\app{i}\\app{i}.exe"),
                        [Mode::Boost, Mode::Limit, Mode::Free][i % 3],
                    )
                })
                .collect();
            let limits: HashMap<String, u32> = (0..n / 3)
                .map(|i| {
                    (
                        format!("c:\\program files\\app{}\\app{}.exe", i * 3 + 1, i * 3 + 1),
                        100,
                    )
                })
                .collect();
            let extra: Vec<(String, u64)> = (0..10)
                .map(|i| (format!("c:\\focus\\f{i}.exe"), 50_000))
                .collect();
            let blocked: Vec<String> = (0..n / 4)
                .map(|i| format!("c:\\blocked\\b{i}.exe"))
                .collect();
            bench(
                &format!("policy::build_modes ({n} rules, per tick)"),
                20_000,
                || {
                    black_box(build_modes(
                        black_box(&modes),
                        &limits,
                        100,
                        &extra,
                        &blocked,
                    ));
                },
            );
        }
        let mut meter = crate::core::rate::RateMeter::default();
        let t0 = std::time::Instant::now();
        let mut total = 0u64;
        let mut tick = 0u64;
        bench("rate::RateMeter::feed (per app per tick)", 200_000, || {
            tick += 1;
            total += 50_000;
            black_box(meter.feed(t0 + std::time::Duration::from_millis(tick * 500), total));
        });
        let mut lane = crate::core::shape::Lane::new(100_000, 0);
        let mut now = 0u64;
        bench(
            "shape::Lane::try_take (per small packet)",
            2_000_000,
            || {
                now += 10_000;
                black_box(lane.try_take(now, 200));
            },
        );
        let mut bucket = crate::core::shape::Lanes::new(100_000, 0);
        let mut now = 0u64;
        bench("shape::Lanes::try_take (per packet)", 2_000_000, || {
            now += 10_000;
            black_box(bucket.try_take(true, now, 1500));
        });
    }

    // Search: the Apps filter over 500 rows, name + path.
    bench("search filter (500 rows, needle 'app42')", 20_000, || {
        let q = "app42";
        let hits = apps
            .iter()
            .filter(|a| {
                crate::core::fmt::contains_lower(&a.name, q)
                    || crate::core::fmt::contains_lower(&a.path, q)
            })
            .count();
        black_box(hits);
    });
    bench("search filter (500 rows, no match)", 20_000, || {
        let q = "zzzznope";
        let hits = apps
            .iter()
            .filter(|a| {
                crate::core::fmt::contains_lower(&a.name, q)
                    || crate::core::fmt::contains_lower(&a.path, q)
            })
            .count();
        black_box(hits);
    });
    // Sort of row references, as the Apps draw does it (the
    // owned-row bench above includes the clone).
    {
        let mut refs: Vec<&AppRow> = apps.iter().collect();
        bench("sort 500 &AppRow by total (draw path)", 20_000, || {
            refs.reverse();
            refs.sort_by(|a, b| AppRow::order(a, b, SortKey::Total, true));
            black_box(&refs);
        });
        bench("sort 500 &AppRow by name (draw path)", 20_000, || {
            refs.reverse();
            refs.sort_by(|a, b| AppRow::order(a, b, SortKey::Name, false));
            black_box(&refs);
        });
    }

    // Config: serialize + parse a 100-rule state, usage text.
    {
        use crate::core::settings::{Mode, State};
        let mut st = State::default();
        for i in 0..100 {
            st.modes.insert(
                format!("c:\\program files\\vendor{i}\\app{i}.exe"),
                [Mode::Boost, Mode::Limit][i % 2],
            );
            if i % 2 == 1 {
                st.limits
                    .insert(format!("c:\\program files\\vendor{i}\\app{i}.exe"), 250);
            }
            if i % 5 == 0 {
                st.blocked.insert(format!("c:\\blocked\\b{i}.exe"), ());
            }
        }
        let text = crate::core::settings::serialize_with(&st, &[]);
        println!("  (settings fixture: {} bytes)", text.len());
        bench("settings::serialize (100 rules)", 20_000, || {
            black_box(crate::core::settings::serialize_with(black_box(&st), &[]));
        });
        bench("settings::parse_full (100 rules)", 20_000, || {
            black_box(crate::core::settings::parse_full(black_box(&text)));
        });
        bench("codec::hex (60-char path)", 200_000, || {
            black_box(crate::core::codec::hex(black_box(
                "c:\\program files\\vendor42\\app42.exe",
            )));
        });
    }
    {
        let text = crate::core::usage::serialize(&u);
        println!("  (usage fixture: {} bytes)", text.len());
        bench("usage::serialize (30x40)", 5_000, || {
            black_box(crate::core::usage::serialize(black_box(&u)));
        });
        bench("usage::recover parse (30x40)", 5_000, || {
            black_box(crate::core::usage::recover(
                crate::core::config::Read::Bytes(text.clone().into_bytes()),
            ));
        });
        bench("usage::ranked_apps (30x40, no query)", 5_000, || {
            black_box(u.ranked_apps(black_box("")));
        });
        bench("usage::ranked_apps (30x40, query)", 5_000, || {
            black_box(u.ranked_apps(black_box("app7")));
        });
        bench("usage::month_total (30 days)", 200_000, || {
            black_box(u.month_total(black_box(29)));
        });
        // Trim on a fresh over-cap copy each time would measure
        // the clone; instead trim an already-trimmed history
        // (the per-minute steady state) and, separately, one
        // fat day rebuilt outside the timed loop is not
        // possible here, so report the steady state.
        let mut u2 = u.clone();
        bench("usage::trim (steady state 30x40)", 20_000, || {
            u2.trim(black_box(29));
            black_box(&u2);
        });
    }

    // Layout/geometry per paint.
    bench("layout::frame+apps_cols+visible_range", 2_000_000, || {
        let f = crate::core::layout::frame(black_box(1280), 800, 1.5, true);
        let cols = crate::core::layout::apps_cols(f.body, 1.5, true);
        let vr = crate::core::layout::visible_range(f.body.h, 28, 500, 500);
        black_box((cols, vr));
    });

    // Update: release-list JSON at GitHub size (30 releases,
    // notes + assets), version compare, journal parse.
    {
        let mut list = String::from("[");
        for v in 0..30 {
            if v > 0 {
                list.push(',');
            }
            list.push_str(&format!(
                "{{\"tag_name\":\"v0.{v}.0\",\"draft\":false,\"prerelease\":false,\
                 \"html_url\":\"https://github.com/iK4w4/Airo/releases/tag/v0.{v}.0\",\
                 \"body\":\"## What's different\\n\\n### Added\\n\\n{}\",\
                 \"assets\":[{{\"name\":\"Airo.exe\",\"size\":1234567,\
                 \"browser_download_url\":\"https://github.com/iK4w4/Airo/releases/download/v0.{v}.0/Airo.exe\",\
                 \"digest\":\"sha256:{}\"}},\
                 {{\"name\":\"Airo.7z\",\"size\":654321,\
                 \"browser_download_url\":\"https://github.com/iK4w4/Airo/releases/download/v0.{v}.0/Airo.7z\",\
                 \"digest\":\"sha256:{}\"}}]}}",
                "- a change worth reading about in some detail\\n".repeat(20),
                "a".repeat(64),
                "b".repeat(64),
            ));
        }
        list.push(']');
        println!("  (release list fixture: {} bytes)", list.len());
        bench(
            "update::parse_release_list_json_kind (30 rel)",
            2_000,
            || {
                let _ = black_box(crate::core::update::parse_release_list_json_kind(
                    black_box(&list),
                    "0.5.2",
                    "",
                    "",
                    false,
                ));
            },
        );
        bench("update::version_cmp", 2_000_000, || {
            black_box(crate::core::update::version_cmp(
                black_box("0.5.2"),
                black_box("0.6.0-beta.1"),
            ));
        });
        let j = crate::core::update::Journal::new(
            "c:\\tools\\Airo.exe".into(),
            "0.5.2".into(),
            "0.6.0".into(),
        );
        let jt = j.serialize();
        bench("update::Journal::parse", 200_000, || {
            black_box(crate::core::update::Journal::parse(black_box(&jt)));
        });
        let data = vec![7u8; 1_000_000];
        bench("sha256_hex (1 MB download verify)", 200, || {
            let mut h = crate::core::sha256::Sha256::new();
            h.update(black_box(&data));
            black_box(h.finalize_hex());
        });
    }
}
