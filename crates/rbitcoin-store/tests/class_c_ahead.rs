//! Class C flushes publish `store/guard/class_c` before the live pages.
//! Open restores that forward image before any slot read.
use crate::testutil::tmp;
use rbitcoin_primitives::Fk;
use rbitcoin_store::header_table::block_header_hash;
use rbitcoin_store::header_table::HeaderRecord;
use rbitcoin_store::store::Store;
use rbitcoin_store::tx_table::{InputRecord, OutputRecord, TxRecord};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn coinbase(h: u32) -> (TxRecord, Vec<InputRecord>, Vec<OutputRecord>) {
    let mut txid = [0u8; 32];
    txid[..4].copy_from_slice(&h.to_le_bytes());
    txid[31] = 0xD9;
    (
        TxRecord {
            txid,
            version: 1,
            locktime: 0,
            input_count: 1,
            output_count: 1,
        },
        vec![InputRecord::coinbase(u32::MAX, vec![0x01], vec![])],
        vec![OutputRecord::unspent(50, vec![0x51])],
    )
}

fn hdr(prev: Fk, parent_hash: [u8; 32], h: u32, merkle: [u8; 32]) -> HeaderRecord {
    let version = 1i32;
    let timestamp = h + 1;
    let bits = 0x207f_ffff;
    let hash = if prev.is_null() {
        block_header_hash(version, &[0u8; 32], &merkle, timestamp, bits, h)
    } else {
        block_header_hash(version, &parent_hash, &merkle, timestamp, bits, h)
    };
    HeaderRecord {
        prev_fk: prev,
        version,
        timestamp,
        bits,
        nonce: h,
        merkle_root: merkle,
        hash,
        size: 0,
        weight: 0,
    }
}

/// Zero the first bytes and the 4 KiB block that holds the 512th range
/// onwards. The write-ahead image is the only copy left.
fn zero_header_and_block(path: &Path) {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&[0u8; 4096]).unwrap();
    file.seek(SeekFrom::Start(4096)).unwrap();
    file.write_all(&[0u8; 4096]).unwrap();
    file.sync_all().unwrap();
    let mut check = [1u8; 4096];
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_exact(&mut check).unwrap();
    assert_eq!(check, [0u8; 4096]);
}

fn class_c_mark(dir: &Path) -> PathBuf {
    dir.join(rbitcoin_store::page_guard::CLASS_C_MARK)
}

#[cfg(debug_assertions)]
#[test]
fn header_txs_pair_crash_and_retry_restore_from_one_mark() {
    let write = rbitcoin_store::ClassCWrite::new();

    // Crash between first and count with torn live pages restores both columns.
    let dir = tmp("class-c-ahead");
    {
        let t = rbitcoin_store::HeaderTxsTable::create(&dir).unwrap();
        t.put_range(&write, Fk(1), Fk(1), 1).unwrap();
        t.flush().unwrap();
        t.put_range(&write, Fk(1), Fk(5), 3).unwrap();
        let h_first = t.first.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_first);
        rbitcoin_store::io_handle::arm_fail_flush(h_first, 1);
        assert!(t.flush().is_err() && class_c_mark(&dir).is_file());
    }
    zero_header_and_block(&dir.join("header_txs_first.body"));
    zero_header_and_block(&dir.join("header_txs_count.body"));
    let t = rbitcoin_store::HeaderTxsTable::open(&dir).unwrap();
    assert_eq!((t.first.get(0).unwrap(), t.count.get(0).unwrap()), (5, 3));
    assert!(!class_c_mark(&dir).exists());

    // Retry rewriting one sidecar after a split crash still restores the pair.
    let dir2 = tmp("class-c-ahead");
    {
        let t = rbitcoin_store::HeaderTxsTable::create(&dir2).unwrap();
        t.put_range(&write, Fk(1), Fk(1), 1).unwrap();
        t.flush().unwrap();
        t.put_range(&write, Fk(1), Fk(5), 3).unwrap();
        let h_first = t.first.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_first);
        rbitcoin_store::io_handle::arm_fail_flush(h_first, 1);
        assert!(t.flush().is_err());
        rbitcoin_store::io_handle::arm_fail_pwrite(h_first, 1);
        assert!(t.flush().is_err());
    }
    let t = rbitcoin_store::HeaderTxsTable::open(&dir2).unwrap();
    assert_eq!((t.first.get(0).unwrap(), t.count.get(0).unwrap()), (5, 3));
}

#[test]
fn header_txs_flush_dirsyncs_the_pair_once() {
    let dir = tmp("class-c-ahead");
    let t = rbitcoin_store::HeaderTxsTable::create(&dir).unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    t.put_range(&write, Fk(1), Fk(1), 1).unwrap();
    rbitcoin_store::file::arm_fsync_dir_trace();
    t.flush().unwrap();
    let dirs = rbitcoin_store::file::take_fsynced_dirs();
    #[cfg(unix)]
    {
        let guard = dir.join("guard");
        assert_eq!(
            dirs.iter().filter(|p| p.as_path() == guard).count(),
            2,
            "the pair should sync guard/ once after the sidecars and once after the unlinks, got {dirs:?}"
        );
        assert!(
            dirs.iter().any(|p| p == dir.path()),
            "creating guard/ must sync the store directory, got {dirs:?}"
        );
    }
    // Windows `fsync_parent_dir` is a no-op, so the trace stays empty.
    #[cfg(not(unix))]
    drop(dirs);
}

#[cfg(debug_assertions)]
#[test]
fn torn_header_txs_block_restores_from_ahead_image() {
    let dir = tmp("class-c-ahead");
    let (h600, h601);
    {
        let s = Store::create_tiny(&dir).unwrap();
        let write = rbitcoin_store::ClassCWrite::new();
        let mut parent_hash = [0u8; 32];
        let mut prev = Fk::NULL;
        let mut last = None;
        for h in 0..600u32 {
            let (rec, ins, outs) = coinbase(h);
            let tx = s
                .put_tx_full_batch_indexed(&[(rec, ins, outs)], true)
                .unwrap()[0];
            let txid = s.txs.body_txid(tx).unwrap();
            let header = hdr(prev, parent_hash, h, txid);
            parent_hash = header.hash;
            let hfk = s.put_header(&header).unwrap();
            s.header_txs.put_range(&write, hfk, tx, 1).unwrap();
            prev = hfk;
            last = Some(hfk);
        }
        s.header_txs.flush().unwrap();
        h600 = last.unwrap();
        assert!(s.header_txs.has_body(h600).unwrap());

        // The 601st range starts in the block that holds ranges 510..=599.
        let (rec, ins, outs) = coinbase(600);
        let tx = s
            .put_tx_full_batch_indexed(&[(rec, ins, outs)], true)
            .unwrap()[0];
        let txid = s.txs.body_txid(tx).unwrap();
        let header = hdr(prev, parent_hash, 600, txid);
        let hfk = s.put_header(&header).unwrap();
        s.header_txs.put_range(&write, hfk, tx, 1).unwrap();
        h601 = hfk;
        let h_first = s.header_txs.first.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_first);
        rbitcoin_store::io_handle::arm_fail_pwrite(h_first, 1);
        assert!(
            s.header_txs.flush().is_err(),
            "the failpoint must stop before the payload flush"
        );
        assert!(class_c_mark(&dir).is_file());
    }

    zero_header_and_block(&dir.join("header_txs_first.body"));
    zero_header_and_block(&dir.join("header_txs_count.body"));
    let s = Store::open_tiny(&dir).unwrap();
    assert!(
        s.header_txs.has_body(h600).unwrap(),
        "the committed 600th range was lost"
    );
    assert!(
        s.header_txs.has_body(h601).unwrap(),
        "the write-ahead 601st range was lost"
    );
    assert_eq!(
        s.header_txs.get_range(h601).unwrap().map(|(f, n)| (f.0, n)),
        Some((601, 1))
    );
    assert_eq!(
        s.header_txs
            .get_range(Fk(1))
            .unwrap()
            .map(|(f, n)| (f.0, n)),
        Some((1, 1)),
        "the page-zero range was not restored"
    );
    assert!(!class_c_mark(&dir).exists());
}

#[cfg(debug_assertions)]
#[test]
fn leftover_ahead_pages_survive_a_later_write() {
    let dir = tmp("class-c-ahead");
    {
        let s = Store::create_tiny(&dir).unwrap();
        let write = rbitcoin_store::ClassCWrite::new();
        let mut parent_hash = [0u8; 32];
        let mut prev = Fk::NULL;
        for h in 0..1100u32 {
            let (rec, ins, outs) = coinbase(h);
            let tx = s
                .put_tx_full_batch_indexed(&[(rec, ins, outs)], true)
                .unwrap()[0];
            let txid = s.txs.body_txid(tx).unwrap();
            let header = hdr(prev, parent_hash, h, txid);
            parent_hash = header.hash;
            let hfk = s.put_header(&header).unwrap();
            s.header_txs.put_range(&write, hfk, tx, 1).unwrap();
            prev = hfk;
            if h == 599 {
                s.header_txs.flush().unwrap();
            }
        }
        let h_first = s.header_txs.first.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_first);
        rbitcoin_store::io_handle::arm_fail_sync(h_first, 1);
        assert!(
            s.header_txs.flush().is_err(),
            "the failpoint must leave the sidecar after a successful payload"
        );
        assert!(class_c_mark(&dir).is_file());

        let (rec, ins, outs) = coinbase(1100);
        let tx = s
            .put_tx_full_batch_indexed(&[(rec, ins, outs)], true)
            .unwrap()[0];
        let txid = s.txs.body_txid(tx).unwrap();
        let header = hdr(prev, parent_hash, 1100, txid);
        let hfk = s.put_header(&header).unwrap();
        s.header_txs.put_range(&write, hfk, tx, 1).unwrap();
        rbitcoin_store::io_handle::arm_fail_pwrite(h_first, 1);
        assert!(
            s.header_txs.flush().is_err(),
            "the later write must replace the sidecar"
        );
    }

    let first = dir.join("header_txs_first.body");
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&first)
        .unwrap();
    file.seek(SeekFrom::Start(4096)).unwrap();
    file.write_all(&[0u8; 4096]).unwrap();
    file.sync_all().unwrap();
    drop(file);

    let s = Store::open_tiny(&dir).unwrap();
    assert!(
        s.header_txs.has_body(Fk(600)).unwrap(),
        "the committed range on the first page was lost"
    );
}

/// The `confirmed[]` sidecar's rename must be durable before the payload
/// write it guards, and its unlink after it: one directory sync each.
#[cfg(debug_assertions)]
#[test]
fn confirmed_flush_dirsyncs_the_sidecar_before_the_payload() {
    use rbitcoin_primitives::Height;
    use rbitcoin_store::chain::ConfirmedTable;
    let dir = rbitcoin_store::testutil::TempDir::labeled("confirmed-dirsync").unwrap();
    let t = ConfirmedTable::create(&dir.path).unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    t.set(&write, Height(0), Fk(1)).unwrap();
    let h_arr = t.arr.file.io_handle();
    let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_arr);
    rbitcoin_store::io_handle::arm_fail_pwrite(h_arr, 1);
    rbitcoin_store::file::arm_fsync_dir_trace();
    assert!(t.flush().is_err(), "the failpoint stops before the payload");
    let before_payload = rbitcoin_store::file::take_fsynced_dirs();
    rbitcoin_store::file::arm_fsync_dir_trace();
    t.flush().unwrap();
    let full = rbitcoin_store::file::take_fsynced_dirs();
    #[cfg(unix)]
    {
        let guard = dir.path.join("guard");
        assert!(
            before_payload.iter().any(|p| p == &guard),
            "the sidecar rename must reach guard/ before the payload, got {before_payload:?}"
        );
        assert!(
            before_payload.iter().any(|p| p == dir.path()),
            "creating guard/ must sync the store directory, got {before_payload:?}"
        );
        assert_eq!(
            full.iter().filter(|p| p.as_path() == guard).count(),
            2,
            "one sync after the sidecar and one after the unlink, got {full:?}"
        );
    }
    // Windows `fsync_parent_dir` is a no-op, so the trace stays empty.
    #[cfg(not(unix))]
    drop((before_payload, full));
}

/// Torn page-0/tip-block restores on grow, block-aligned shrink, shrink to
/// empty, and replay when the sidecar remains after payload flush.
#[cfg(debug_assertions)]
#[test]
fn confirmed_torn_page_zero_shrink_and_after_payload_replay() {
    use rbitcoin_primitives::Height;
    use rbitcoin_store::chain::ConfirmedTable;
    let write = rbitcoin_store::ClassCWrite::new();

    // Grow past page 0 (height 600).
    let d1 = rbitcoin_store::testutil::TempDir::labeled("confirmed-ahead").unwrap();
    let p1 = d1.path.join("confirmed.body");
    {
        let t = ConfirmedTable::create(&d1.path).unwrap();
        for h in 0..600u32 {
            t.set(&write, Height(h), Fk(u64::from(h) + 1)).unwrap();
        }
        t.flush().unwrap();
        t.set(&write, Height(600), Fk(601)).unwrap();
        let h_arr = t.arr.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_arr);
        rbitcoin_store::io_handle::arm_fail_pwrite(h_arr, 1);
        assert!(t.flush().is_err() && class_c_mark(&d1.path).is_file());
    }
    zero_header_and_block(&p1);
    let t = ConfirmedTable::open(&d1.path).unwrap();
    assert_eq!(
        (
            t.tip_height(),
            t.get(Height(0)).unwrap(),
            t.get(Height(599)).unwrap(),
            t.get(Height(600)).unwrap(),
            class_c_mark(&d1.path).exists(),
        ),
        (
            Some(Height(600)),
            Some(Fk(1)),
            Some(Fk(600)),
            Some(Fk(601)),
            false
        )
    );

    // Block-aligned shrink (16 B header + 510 slots == 4 KiB).
    let d2 = rbitcoin_store::testutil::TempDir::labeled("confirmed-aligned").unwrap();
    let p2 = d2.path.join("confirmed.body");
    {
        let t = ConfirmedTable::create(&d2.path).unwrap();
        for h in 0..512u32 {
            t.set(&write, Height(h), Fk(u64::from(h) + 1)).unwrap();
        }
        t.flush().unwrap();
        t.disconnect_tip(&write, Height(511)).unwrap();
        t.disconnect_tip(&write, Height(510)).unwrap();
        let h_arr = t.arr.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_arr);
        rbitcoin_store::io_handle::arm_fail_flush(h_arr, 1);
        assert!(t.flush().is_err() && class_c_mark(&d2.path).is_file());
    }
    zero_header_and_block(&p2);
    let t = ConfirmedTable::open(&d2.path).unwrap();
    assert_eq!(
        (
            t.tip_height(),
            t.get(Height(0)).unwrap(),
            t.get(Height(509)).unwrap()
        ),
        (Some(Height(509)), Some(Fk(1)), Some(Fk(510)))
    );

    // Shrink to empty.
    let d3 = rbitcoin_store::testutil::TempDir::labeled("confirmed-empty").unwrap();
    let p3 = d3.path.join("confirmed.body");
    {
        let t = ConfirmedTable::create(&d3.path).unwrap();
        t.set(&write, Height(0), Fk(1)).unwrap();
        t.flush().unwrap();
        t.disconnect_tip(&write, Height(0)).unwrap();
        let h_arr = t.arr.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_arr);
        rbitcoin_store::io_handle::arm_fail_flush(h_arr, 1);
        assert!(t.flush().is_err() && class_c_mark(&d3.path).is_file());
    }
    zero_header_and_block(&p3);
    let t = ConfirmedTable::open(&d3.path).unwrap();
    assert_eq!(
        (t.tip_height(), class_c_mark(&d3.path).exists()),
        (None, false)
    );

    // Sidecar left after payload landed replays cleanly.
    let d4 = rbitcoin_store::testutil::TempDir::labeled("confirmed-after").unwrap();
    {
        let t = ConfirmedTable::create(&d4.path).unwrap();
        for h in 0..520u32 {
            t.set(&write, Height(h), Fk(u64::from(h) + 1)).unwrap();
        }
        let h_arr = t.arr.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_arr);
        rbitcoin_store::io_handle::arm_fail_sync(h_arr, 1);
        assert!(t.flush().is_err() && class_c_mark(&d4.path).is_file());
    }
    let t = ConfirmedTable::open(&d4.path).unwrap();
    assert_eq!(
        (
            t.tip_height(),
            t.get(Height(0)).unwrap(),
            t.get(Height(519)).unwrap(),
            class_c_mark(&d4.path).exists(),
        ),
        (Some(Height(519)), Some(Fk(1)), Some(Fk(520)), false)
    );
}

#[cfg(debug_assertions)]
#[test]
fn one_header_txs_failpoint_does_not_clear_another_path() {
    let a = rbitcoin_store::testutil::TempDir::labeled("ahead-a").unwrap();
    let b = rbitcoin_store::testutil::TempDir::labeled("ahead-b").unwrap();
    let ta = rbitcoin_store::HeaderTxsTable::create(&a.path).unwrap();
    let tb = rbitcoin_store::HeaderTxsTable::create(&b.path).unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    ta.put_range(&write, Fk(1), Fk(1), 1).unwrap();
    tb.put_range(&write, Fk(1), Fk(1), 1).unwrap();
    let ha = ta.first.file.io_handle();
    let hb = tb.first.file.io_handle();
    let _ga = rbitcoin_store::io_handle::FaultGuard::handle(ha);
    let _gb = rbitcoin_store::io_handle::FaultGuard::handle(hb);
    rbitcoin_store::io_handle::arm_fail_pwrite(ha, 1);
    rbitcoin_store::io_handle::arm_fail_pwrite(hb, 1);
    assert!(tb.flush().is_err(), "path b was armed");
    assert!(
        ta.flush().is_err(),
        "arming path b cleared the failpoint for path a"
    );
    rbitcoin_store::io_handle::arm_fail_sync(ha, 1);
    rbitcoin_store::io_handle::arm_fail_sync(hb, 1);
    assert!(tb.flush().is_err(), "path b payload failpoint was armed");
    assert!(
        ta.flush().is_err(),
        "arming path b cleared the payload failpoint for path a"
    );
}

#[cfg(debug_assertions)]
#[test]
fn confirmed_mixed_committed_slot_restores_from_ahead() {
    use rbitcoin_primitives::Height;
    use rbitcoin_store::chain::ConfirmedTable;
    let write = rbitcoin_store::ClassCWrite::new();

    for (label, count, target, val, checks) in [
        (
            "c-one-page",
            80u32,
            40u32,
            9_001u64,
            [(39u32, 40u64), (40, 9_001), (41, 42)],
        ),
        (
            "c-from-first",
            600,
            0,
            9_002,
            [(0, 9_002), (1, 2), (599, 600)],
        ),
    ] {
        let dir = rbitcoin_store::testutil::TempDir::labeled(label).unwrap();
        let path = dir.path.join("confirmed.body");
        {
            let t = ConfirmedTable::create(&dir.path).unwrap();
            for h in 0..count {
                t.set(&write, Height(h), Fk(u64::from(h) + 1)).unwrap();
            }
            t.flush().unwrap();
            t.set(&write, Height(target), Fk(val)).unwrap();
            let h_arr = t.arr.file.io_handle();
            let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_arr);
            rbitcoin_store::io_handle::arm_fail_pwrite(h_arr, 1);
            assert!(t.flush().is_err() && class_c_mark(&dir.path).is_file());
        }
        zero_header_and_block(&path);
        let t = ConfirmedTable::open(&dir.path).unwrap();
        for (h, want) in checks {
            assert_eq!(t.get(Height(h)).unwrap(), Some(Fk(want)), "{label} h={h}");
        }
        assert_eq!(t.tip_height(), Some(Height(count - 1)), "{label}");
    }
}

/// An fd-only `header_txs` pair lands under one mark: a split failure restores
/// via the armed mark, and reads/flush refuse until reopen.
#[cfg(debug_assertions)]
#[test]
fn fd_only_header_txs_pair_mark_restore_and_read_refusal() {
    use rbitcoin_store::chain::HeaderTxsTable;
    let write = rbitcoin_store::ClassCWrite::new();

    let d1 = rbitcoin_store::testutil::TempDir::labeled("c-fd-pair").unwrap();
    {
        let t = HeaderTxsTable::create(&d1.path).unwrap();
        t.put_range(&write, Fk(1), Fk(1), 1).unwrap();
        t.flush().unwrap();
    }
    {
        let t = rbitcoin_store::array_table::with_class_c_inram_max_bytes(0, || {
            HeaderTxsTable::open(&d1.path).unwrap()
        });
        let h_count = t.count.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_count);
        rbitcoin_store::io_handle::arm_fail_pwrite(h_count, 1);
        assert!(t.put_range(&write, Fk(1), Fk(5), 3).is_err());
    }
    assert!(rbitcoin_store::page_guard::restore_store_group(
        &d1.path,
        rbitcoin_store::page_guard::CLASS_C_MARK,
    )
    .unwrap());
    assert_eq!(
        HeaderTxsTable::open(&d1.path)
            .unwrap()
            .get_range(Fk(1))
            .unwrap(),
        Some((Fk(5), 3))
    );

    let d2 = rbitcoin_store::testutil::TempDir::labeled("c-fd-pair-read").unwrap();
    {
        let t = HeaderTxsTable::create(&d2.path).unwrap();
        t.put_range(&write, Fk(1), Fk(1), 1).unwrap();
        t.flush().unwrap();
    }
    {
        let t = rbitcoin_store::array_table::with_class_c_inram_max_bytes(0, || {
            HeaderTxsTable::open(&d2.path).unwrap()
        });
        let h_count = t.count.file.io_handle();
        let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_count);
        rbitcoin_store::io_handle::arm_fail_pwrite(h_count, 1);
        assert!(t.put_range(&write, Fk(1), Fk(5), 3).is_err());
        assert!(matches!(
            t.get_range(Fk(1)),
            Err(rbitcoin_store::error::StoreError::NeedsReopen(_))
        ));
        assert!(t.flush().is_err(), "flush passed over a torn pair");
    }
    assert_eq!(
        HeaderTxsTable::open(&d2.path)
            .unwrap()
            .get_range(Fk(1))
            .unwrap(),
        Some((Fk(5), 3))
    );
}

/// A `confirmed` table of `n` flushed slots, reopened fd-only.
#[cfg(debug_assertions)]
fn fd_only_confirmed(dir: &Path, n: u32) -> rbitcoin_store::chain::ConfirmedTable {
    use rbitcoin_primitives::Height;
    use rbitcoin_store::chain::ConfirmedTable;
    {
        let t = ConfirmedTable::create(dir).unwrap();
        let write = rbitcoin_store::ClassCWrite::new();
        for h in 0..n {
            t.set(&write, Height(h), Fk(u64::from(h) + 1)).unwrap();
        }
        t.flush().unwrap();
    }
    let t = rbitcoin_store::array_table::with_class_c_inram_max_bytes(0, || {
        ConfirmedTable::open(dir).unwrap()
    });
    assert_eq!(t.arr.l2_resident_bytes(), 0, "not fd-only");
    t
}

/// Crash cases of the write-ahead image. Each write stops at its last sync,
/// with every live byte written and the mark still armed. Garbage in every
/// page it wrote stands for a torn write. Restore must give the bytes a table
/// that never crashed has, from images of those pages and no others.
#[cfg(debug_assertions)]
#[test]
fn every_page_a_crash_tears_is_restored_byte_for_byte() {
    use rbitcoin_store::array_table::with_class_c_inram_max_bytes;
    use rbitcoin_store::chain::ConfirmedTable;
    use rbitcoin_store::io_handle::{arm_fail_flush, arm_fail_pwrite, arm_fail_sync, FaultGuard};
    use rbitcoin_store::page_guard::{restore_store_group, CLASS_C_MARK};
    use std::collections::BTreeSet;

    const PAGE: usize = 4096;
    // The header is 16 bytes, so page 0 ends with slot 509.
    let page_of = |slot: u64| (16 + slot as usize * 8) / PAGE;
    let old = |slot: u64| 0x0101_0101_0101_0101 * (slot % 200 + 1);
    let write = rbitcoin_store::ClassCWrite::new();

    // (slots before, a gap is zeroed, slots written)
    let rows: &[(u64, bool, &[u64])] = &[
        (1200, false, &[509]),
        (1200, false, &[510]),
        (1200, false, &[509, 510]),
        (5000, false, &[4000]),
        (5000, false, &[4000, 10]),
        (0, false, &[0]),
        (507, false, &[507, 508, 509]),
        (510, false, &[510]),
        (508, false, &[3, 508, 509, 510, 511]),
        (505, true, &[505]),
        (505, true, &[509]),
        (505, true, &[1600]),
        (1600, true, &[2700]),
        (600, true, &[3, 2100]),
        // The gap is more than the 1 MiB one write of zeros takes.
        (505, true, &[140_000]),
    ];
    for in_ram in [false, true] {
        for &(before, zero_gap, slots) in rows {
            let label = format!("in_ram={in_ram} before={before} slots={slots:?}");
            let after = before.max(slots.iter().max().unwrap() + 1);
            let pairs: Vec<(u64, u64)> = slots.iter().map(|&s| (s, !old(s))).collect();
            let mut model: Vec<u64> = (0..before).map(old).collect();
            model.resize(after as usize, 0);
            for &(slot, value) in &pairs {
                model[slot as usize] = value;
            }
            let clean = rbitcoin_store::testutil::TempDir::labeled("torn-clean").unwrap();
            let t = ConfirmedTable::create(&clean.path).unwrap();
            let all: Vec<(u64, u64)> = (0..).zip(model.iter().copied()).collect();
            t.arr.set_many(&write, &all).unwrap();
            t.flush().unwrap();
            let handle = t.arr.file.io_handle();
            let fault = FaultGuard::handle(handle);
            arm_fail_pwrite(handle, 1);
            t.flush()
                .expect("a flush with nothing dirty writes nothing");
            drop(fault);
            drop(t);
            let mut want = std::fs::read(clean.path.join("confirmed.body")).unwrap();
            want.truncate(16 + model.len() * 8);

            // A reorg cut the table to `before`, so old bytes can follow it.
            let dir = rbitcoin_store::testutil::TempDir::labeled("torn").unwrap();
            let body = dir.path.join("confirmed.body");
            {
                let t = ConfirmedTable::create(&dir.path).unwrap();
                let all: Vec<(u64, u64)> = (0..after + 600).map(|s| (s, old(s))).collect();
                t.arr.set_many(&write, &all).unwrap();
                t.flush().unwrap();
            }
            let cap = if in_ram { u64::MAX } else { 0 };
            let t = with_class_c_inram_max_bytes(cap, || ConfirmedTable::open(&dir.path).unwrap());
            assert_eq!(t.arr.l2_resident_bytes() > 0, in_ram, "{label}");
            t.arr.truncate(&write, before).unwrap();
            t.flush().unwrap();

            let unwritten = std::fs::read(&body).unwrap();
            let handle = t.arr.file.io_handle();
            let fault = FaultGuard::handle(handle);
            let set = || match zero_gap {
                true => t.arr.set_many_zero_gap(&write, &pairs),
                false => t.arr.set_many(&write, &pairs),
            };
            let mut torn: BTreeSet<usize> = BTreeSet::new();
            if in_ram {
                set().unwrap();
                arm_fail_flush(handle, 1);
                assert!(t.flush().is_err(), "{label}");
                // A flush rewrites everything from the first dirty slot.
                let first = *slots.iter().min().unwrap();
                let first = if zero_gap { first.min(before) } else { first };
                torn.insert(0);
                torn.extend(page_of(first)..=page_of(after - 1));
            } else {
                arm_fail_sync(handle, 1);
                assert!(set().is_err(), "{label}");
                torn.extend(slots.iter().map(|&s| page_of(s)));
                if after > before {
                    torn.insert(0);
                }
                if zero_gap {
                    torn.extend(page_of(before)..=page_of(after - 1));
                }
            }
            // Before the close: another test can be given the same handle.
            drop(fault);
            drop(t);
            let live = std::fs::read(&body).unwrap();
            assert!(live[..want.len()] == want, "{label}: live bytes");
            for (i, was) in unwritten.chunks(PAGE).enumerate() {
                let now = &live[i * PAGE..][..was.len()];
                assert!(torn.contains(&i) || now == was, "{label}: page {i}");
            }
            let mark = std::fs::metadata(dir.path.join(CLASS_C_MARK)).unwrap();
            let record = 2 + "confirmed.body".len() + 8 + PAGE;
            assert_eq!(mark.len() as usize / record, torn.len(), "{label}: images");

            let mut file = std::fs::OpenOptions::new().write(true).open(&body).unwrap();
            for page in &torn {
                file.seek(SeekFrom::Start((page * PAGE) as u64)).unwrap();
                file.write_all(&[0xA5; PAGE]).unwrap();
            }
            file.sync_all().unwrap();
            drop(file);
            assert!(restore_store_group(&dir.path, CLASS_C_MARK).unwrap());
            let restored = std::fs::read(&body).unwrap();
            assert!(restored[..want.len()] == want, "{label}: restored bytes");
            let t = ConfirmedTable::open(&dir.path).unwrap();
            assert_eq!(t.arr.len(), after, "{label}");
        }
    }
}

/// An fd-only truncate refuses while a mark is armed and after a failed
/// `guard/` dir sync (even though the mark was unlinked).
#[cfg(debug_assertions)]
#[test]
fn fd_truncate_refuses_under_armed_mark_and_failed_dir_sync() {
    use rbitcoin_primitives::Height;
    let write = rbitcoin_store::ClassCWrite::new();

    let d1 = rbitcoin_store::testutil::TempDir::labeled("c-fd-trunc").unwrap();
    let t = fd_only_confirmed(&d1.path, 5000);
    let h_arr = t.arr.file.io_handle();
    let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_arr);
    rbitcoin_store::io_handle::arm_fail_pwrite(h_arr, 1);
    assert!(t.set(&write, Height(10), Fk(7)).is_err() && class_c_mark(&d1.path).is_file());
    assert!(matches!(
        t.disconnect_tip(&write, Height(4999)),
        Err(rbitcoin_store::error::StoreError::NeedsReopen(_))
    ));
    assert_eq!(t.tip_height(), Some(Height(4999)));

    let d2 = rbitcoin_store::testutil::TempDir::labeled("c-fd-dirsync").unwrap();
    let t = fd_only_confirmed(&d2.path, 5000);
    {
        let _g = rbitcoin_store::io_handle::FaultGuard::thread();
        rbitcoin_store::io_handle::arm_fail_dir_sync_after(2, 1);
        assert!(t.set(&write, Height(10), Fk(7)).is_err() && !class_c_mark(&d2.path).exists());
    }
    assert!(rbitcoin_store::page_guard::refuse_if_latched(t.arr.file.path()).is_err());
    assert!(matches!(
        t.disconnect_tip(&write, Height(4999)),
        Err(rbitcoin_store::error::StoreError::NeedsReopen(_))
    ));
    assert_eq!(t.tip_height(), Some(Height(4999)));
    assert!(t.set(&write, Height(11), Fk(8)).is_err() && t.flush().is_err());
}

/// Each `header_txs` column picks RAM or fd from its own length. A pair whose
/// lengths straddle the RAM cap would open as one fd column and one RAM
/// column, and no single mark covers a write to that pair. Open refuses it.
#[cfg(debug_assertions)]
#[test]
fn header_txs_pair_on_two_tiers_refuses_open() {
    use rbitcoin_store::chain::HeaderTxsTable;
    let dir = rbitcoin_store::testutil::TempDir::labeled("c-mixed-pair").unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    {
        let t = HeaderTxsTable::create(&dir.path).unwrap();
        t.put_range(&write, Fk(1), Fk(1), 1).unwrap();
        t.first.set_zero_gap(&write, 1, 2).unwrap();
        t.flush().unwrap();
        assert_eq!((t.first.len(), t.count.len()), (2, 1));
    }
    let opened = rbitcoin_store::array_table::with_class_c_inram_max_bytes(8, || {
        HeaderTxsTable::open(&dir.path)
    });
    match opened {
        Err(rbitcoin_store::error::StoreError::Corrupt(m)) => {
            assert!(m.contains("header_txs"), "{m}")
        }
        Err(other) => panic!("wrong refusal: {other}"),
        Ok(_) => panic!("open accepted a header_txs pair split across tiers"),
    }
}

/// Class A first on the fd tier: an fd-only `header_txs` pair is durable
/// when its put returns, so the creates it names are synced before it. A
/// failed Class A sync leaves no range naming them.
#[cfg(debug_assertions)]
#[test]
fn fd_header_ranges_sync_class_a_before_the_pair() {
    let dir = rbitcoin_store::testutil::TempDir::labeled("c-fd-class-a").unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    {
        let s = Store::create_tiny(&dir.path).unwrap();
        s.put_tx_full_batch_indexed(&[coinbase(1)], false).unwrap();
        s.put_header_ranges(&write, &[(Fk(1), Fk(1), 1)]).unwrap();
        s.flush_header_archive().unwrap();
    }
    let s = rbitcoin_store::array_table::with_class_c_inram_max_bytes(0, || {
        Store::open_tiny(&dir.path).unwrap()
    });
    assert_eq!(s.header_txs.first.l2_resident_bytes(), 0, "not fd-only");
    s.put_tx_full_batch_indexed(&[coinbase(2)], false).unwrap();
    rbitcoin_store::io_handle::arm_fail_sync(s.txs.txids.file.io_handle(), 1);
    assert!(
        s.put_header_ranges(&write, &[(Fk(2), Fk(2), 1)]).is_err(),
        "an fd pair was stored over an unsynced Class A"
    );
    assert_eq!(s.header_txs.get_range(Fk(2)).unwrap(), None);
}

/// A pair read already waiting when an fd pair write fails between its
/// columns checks the failed-write latch in the sample it returns, so it
/// never returns the new `first` beside the old `count`.
#[cfg(debug_assertions)]
#[test]
fn a_waiting_pair_read_sees_a_failed_fd_pair_write() {
    use rbitcoin_store::chain::HeaderTxsTable;
    use std::time::{Duration, Instant};
    let dir = rbitcoin_store::testutil::TempDir::labeled("c-fd-pair-wait").unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    {
        let t = HeaderTxsTable::create(&dir.path).unwrap();
        t.put_range(&write, Fk(1), Fk(1), 1).unwrap();
        t.flush().unwrap();
    }
    let t = rbitcoin_store::array_table::with_class_c_inram_max_bytes(0, || {
        HeaderTxsTable::open(&dir.path).unwrap()
    });
    let h_count = t.count.file.io_handle();
    let _g = rbitcoin_store::io_handle::FaultGuard::handle(h_count);
    rbitcoin_store::io_handle::arm_fail_pwrite(h_count, 1);
    std::thread::scope(|scope| {
        // The writer stops on the mark lock with its pair counter odd.
        let marks = rbitcoin_store::page_guard::hold_marks();
        let writer = scope.spawn(|| {
            let write = rbitcoin_store::ClassCWrite::new();
            t.put_range(&write, Fk(1), Fk(5), 3)
        });
        while !t.write_lock_held() {
            std::thread::yield_now();
        }
        t.watch_pair_reads();
        let reader = scope.spawn(|| t.get_range(Fk(1)));
        // The reader waits on the odd generation before the write fails.
        let start = Instant::now();
        while !t.pair_read_saw_odd() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the reader never saw the odd pair generation"
            );
            std::thread::yield_now();
        }
        drop(marks);
        assert!(writer.join().unwrap().is_err());
        match reader.join().unwrap() {
            Err(rbitcoin_store::error::StoreError::NeedsReopen(_)) => {}
            other => panic!("a waiting read accepted a failed pair write: {other:?}"),
        }
    });
}

/// A dirty Class C flush syncs the table in a single barrier that already
/// sees its final header length. It does not write the length again in a
/// `flush`, nor sync the file again to clear the mark.
#[cfg(debug_assertions)]
#[test]
fn class_c_flush_syncs_the_final_length_under_one_barrier() {
    use rbitcoin_store::chain::ConfirmedTable;
    use rbitcoin_store::file::TracedWrite;
    let dir = rbitcoin_store::testutil::TempDir::labeled("class-c-one-sync").unwrap();
    let t = ConfirmedTable::create(&dir.path).unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    for h in 0..520u32 {
        t.set(&write, rbitcoin_primitives::Height(h), Fk(u64::from(h) + 1))
            .unwrap();
    }
    let path = t.arr.file.path().to_path_buf();

    rbitcoin_store::file::arm_write_trace();
    rbitcoin_store::file::arm_sync_barrier_trace(std::slice::from_ref(&path));
    t.flush().unwrap();
    let barriers = rbitcoin_store::file::take_sync_barrier_trace();
    let writes = rbitcoin_store::file::take_write_trace();
    assert!(!class_c_mark(&dir.path).exists(), "the mark is cleared");

    // A page write that extends the file publishes the length as it goes, so
    // the last page's write names the final length and `set_logical_len`
    // writes it once more. The flush must not add a third write, as `flush`
    // used to before the barrier.
    let is_length = |w: &TracedWrite| matches!(w, TracedWrite::Write { path: p, offset: 8, len: 8 } if *p == path);
    let last_payload = writes
        .iter()
        .rposition(|w| {
            matches!(w, TracedWrite::Write { path: p, .. } if *p == path) && !is_length(w)
        })
        .expect("the flush writes payload");
    let final_length_writes = writes[last_payload..]
        .iter()
        .filter(|w| is_length(w))
        .count();
    assert_eq!(
        final_length_writes, 2,
        "no length write after `set_logical_len`: {writes:?}"
    );

    // Every data sync of the file is traced: the overlapped barrier, `flush`,
    // and the per-file `sync_file_data` a mark clear would run. The dirty
    // flush syncs the table exactly once.
    let on_file: Vec<_> = barriers
        .iter()
        .filter(|b| b.synced.contains(&path))
        .collect();
    assert_eq!(on_file.len(), 1, "the table is synced once: {barriers:?}");
    let logical = t.arr.file.logical_len();
    assert_eq!(
        on_file[0].headers,
        vec![(path.clone(), logical)],
        "the barrier covers the new header length"
    );

    // A clean table is not synced again.
    rbitcoin_store::file::arm_sync_barrier_trace(std::slice::from_ref(&path));
    t.flush().unwrap();
    assert!(rbitcoin_store::file::take_sync_barrier_trace().is_empty());
}

/// Dirty Class C tables flushed together share one overlapped barrier: the
/// flush does not sync them one after another. `HeaderTxsTable` flushes its
/// `first` and `count` tables in one call.
#[cfg(debug_assertions)]
#[test]
fn class_c_flush_syncs_several_dirty_tables_in_one_barrier() {
    let dir = rbitcoin_store::testutil::TempDir::labeled("class-c-one-barrier").unwrap();
    let t = rbitcoin_store::HeaderTxsTable::create(&dir.path).unwrap();
    let write = rbitcoin_store::ClassCWrite::new();
    for h in 1..=600u64 {
        t.put_range(&write, Fk(h), Fk(h), 1).unwrap();
    }
    let first = t.first.file.path().to_path_buf();
    let count = t.count.file.path().to_path_buf();
    assert_ne!(first, count);

    rbitcoin_store::file::arm_sync_barrier_trace(&[]);
    t.flush().unwrap();
    let barriers = rbitcoin_store::file::take_sync_barrier_trace();
    assert!(!class_c_mark(&dir.path).exists(), "the mark is cleared");

    let touching: Vec<_> = barriers
        .iter()
        .filter(|b| b.synced.contains(&first) || b.synced.contains(&count))
        .collect();
    assert_eq!(
        touching.len(),
        1,
        "both tables sync in one barrier, not one each: {barriers:?}"
    );
    assert!(
        touching[0].synced.contains(&first) && touching[0].synced.contains(&count),
        "the barrier names both tables: {barriers:?}"
    );
}
