use jump_core::{Controller, ScreenshotOpts};
use std::time::Instant;

fn main() -> jump_core::Result<()> {
    let c = Controller::new()?;
    println!("dpi: {:?}", c.dpi_init());

    let t = Instant::now();
    let monitors = c.monitors()?;
    println!(
        "monitors ({} in {:.1}ms):",
        monitors.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    for m in &monitors {
        println!(
            "  [{}] {} {} {}x{}+{},{} primary={} dpi={} scale={}",
            m.index, m.name, m.device, m.width, m.height, m.x, m.y, m.primary, m.dpi, m.scale
        );
    }

    let state = c.state()?;
    println!(
        "state: cursor=({}, {}) idle={}s elevated={} mem={}/{}MB windows={} fg={:?}",
        state.cursor.x,
        state.cursor.y,
        state.idle_seconds,
        state.elevated,
        state.memory_used_mb,
        state.memory_total_mb,
        state.window_count,
        state
            .foreground
            .as_ref()
            .map(|w| format!("{} / {}", w.app, w.title))
    );

    let t = Instant::now();
    let wins = c.windows()?;
    println!(
        "windows ({} in {:.1}ms):",
        wins.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    for w in wins.iter().take(10) {
        println!(
            "  z={} [{}] {} | {} | {:?} | focused={} minimized={}",
            w.z, w.id, w.app, w.title, w.rect, w.focused, w.minimized
        );
    }

    for i in 0..3 {
        let shot = c.screenshot(&ScreenshotOpts::default())?;
        println!(
            "shot #{i}: {}x{} screen={:?} jpeg={}B capture={}ms resize={}ms encode={}ms total={}ms",
            shot.width,
            shot.height,
            shot.screen,
            shot.jpeg_bytes,
            shot.capture_ms,
            shot.resize_ms,
            shot.encode_ms,
            shot.total_ms
        );
        if i == 2 {
            std::fs::create_dir_all(r"C:\Users\Admin\AppData\Local\Temp\opencode").ok();
            std::fs::write(
                r"C:\Users\Admin\AppData\Local\Temp\opencode\jump_smoke.jpg",
                &shot.bytes,
            )?;
            println!("  saved C:\\Users\\Admin\\AppData\\Local\\Temp\\opencode\\jump_smoke.jpg");
        }
    }

    let t = Instant::now();
    let apps = c.apps(Some("notepad"), false)?;
    println!(
        "apps ('notepad') matched {} of {} in {:.1}ms:",
        apps.count,
        apps.total,
        t.elapsed().as_secs_f64() * 1000.0
    );
    for a in &apps.apps {
        println!(
            "  [{}] {} running={} launch={} target={:?}",
            a.kind, a.name, a.running, a.launch, a.target
        );
    }

    let all = c.apps(None, false)?;
    println!(
        "apps total matched {} (total {}), first 15:",
        all.count, all.total
    );
    for a in all.apps.iter().take(15) {
        println!("  {} ({}) running={}", a.name, a.kind, a.running);
    }
    Ok(())
}
