use dspkg_pick::{GamePicker, GameTarget, PickerOptions};

#[tokio::main]
async fn main() -> dspkg_pick::Result<()> {
    let mut args = std::env::args().skip(1);
    let target_arg = args.next().unwrap_or_else(|| "mk".to_string());
    let resource_path = args
        .next()
        .unwrap_or_else(|| "soundMod.xml".to_string());

    let target = match target_arg.as_str() {
        "mk" => GameTarget::MirKorabley,
        "wows" => GameTarget::Wows { mirror: None },
        "wows-cn" => GameTarget::WowsCn,
        other => {
            eprintln!("Unknown target '{other}'. Use: mk | wows | wows-cn");
            std::process::exit(2);
        }
    };

    let mut picker = GamePicker::connect(target, PickerOptions::default()).await?;
    let file = picker.extract_file(&resource_path).await?;
    let stats = picker.total_stats();

    println!(
        "Extracted '{}' ({} bytes) via {:?}",
        file.path,
        file.data.len(),
        file.location
    );
    println!(
        "Transfer stats: {} HTTP requests, {} bytes downloaded",
        stats.http_requests, stats.bytes_downloaded
    );
    Ok(())
}
