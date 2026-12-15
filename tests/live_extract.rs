use dspkg_pick::{CompressionMethod, GamePicker, GameTarget, PickerOptions, ResourceLocation};

#[tokio::test]
#[ignore = "Requires live network access to LGC CDN"]
async fn live_mk_loose_store_and_oodle() {
    let mut picker = GamePicker::connect(GameTarget::MirKorabley, PickerOptions::default())
        .await
        .expect("connect MK.RU.PRODUCTION");

    // 1. Loose file from `locale` part
    let mo = picker
        .extract_file("texts/ru/LC_MESSAGES/global.mo")
        .await
        .expect("extract loose global.mo");
    assert!(mo.data.len() > 100_000, "unexpectedly small .mo");
    let magic = u32::from_le_bytes(mo.data[0..4].try_into().unwrap());
    assert!(
        magic == 0x9504_12de || magic == 0xde12_0495,
        "invalid MO magic: 0x{magic:08x}"
    );
    assert!(matches!(mo.location, ResourceLocation::Loose { .. }));
    println!(
        "[MK loose] {} -> {} bytes, stats={:?}",
        mo.path,
        mo.data.len(),
        picker.total_stats()
    );

    // 2. Store-compressed packed file from `basecontent.idx`
    let xml = picker
        .extract_file("soundMod.xml")
        .await
        .expect("extract packed soundMod.xml");
    let text = String::from_utf8_lossy(&xml.data);
    assert!(text.contains('<'), "soundMod.xml does not look like XML");
    assert!(matches!(xml.location, ResourceLocation::Packed { .. }));
    println!(
        "[MK store] {} -> {} bytes, loc={:?}, stats={:?}",
        xml.path,
        xml.data.len(),
        xml.location,
        picker.total_stats()
    );

    // 3. Oodle-compressed packed file from `crates.idx` (pick lowest offset to minimize transfer)
    let crates_entries = picker
        .list_resources(Some("crates.idx"))
        .await
        .expect("list crates.idx");
    let oodle_target = crates_entries
        .into_iter()
        .filter_map(|e| match e.location {
            ResourceLocation::Packed {
                offset,
                compression: CompressionMethod::Oodle { .. },
                unpacked_size,
                ..
            } if unpacked_size > 0 => Some((offset, unpacked_size, e.path)),
            _ => None,
        })
        .min_by_key(|(offset, _, _)| *offset)
        .expect("at least one Oodle entry in crates.idx");

    let oodle_file = picker
        .extract_file(&oodle_target.2)
        .await
        .expect("extract Oodle resource");
    assert_eq!(oodle_file.data.len(), oodle_target.1 as usize);
    println!(
        "[MK oodle] {} -> {} bytes (offset={}), stats={:?}",
        oodle_file.path,
        oodle_file.data.len(),
        oodle_target.0,
        picker.total_stats()
    );
}

#[tokio::test]
#[ignore = "Requires live network access to WGC CDN"]
async fn live_wows_packed_zlib() {
    let mut picker = GamePicker::connect(
        GameTarget::Wows { mirror: None },
        PickerOptions::default(),
    )
    .await
    .expect("connect WOWS.WW.PRODUCTION");

    let entries = picker
        .list_resources(Some("basecontent.idx"))
        .await
        .expect("list basecontent.idx");
    let zlib_target = entries
        .into_iter()
        .filter_map(|e| match e.location {
            ResourceLocation::Packed {
                offset,
                compression: CompressionMethod::Zlib { .. },
                unpacked_size,
                ..
            } if unpacked_size > 0 => Some((offset, unpacked_size, e.path)),
            _ => None,
        })
        .min_by_key(|(offset, _, _)| *offset)
        .expect("at least one Zlib entry in basecontent.idx");

    let file = picker
        .extract_file(&zlib_target.2)
        .await
        .expect("extract Zlib resource");
    assert_eq!(file.data.len(), zlib_target.1 as usize);
    println!(
        "[WoWs zlib] {} -> {} bytes (offset={}), stats={:?}",
        file.path,
        file.data.len(),
        zlib_target.0,
        picker.total_stats()
    );
}
