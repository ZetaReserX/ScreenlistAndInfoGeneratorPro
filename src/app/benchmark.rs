use super::*;
use std::env;
use std::hash::{DefaultHasher, Hash, Hasher};

fn number(name: &str, default: usize) -> usize {
    env::var(name).map_or(default, |v| v.parse().expect(name))
}

#[test]
fn cached_sheet_keeps_frame_order_and_resizes_only_mismatched_images() {
    let mut params = ScreenlistApp::new().params;
    params.columns = 2;
    params.grid_width = 182;
    params.show_timestamps = false;
    let frame = |width, color| CapturedFrame {
        timestamp: 1.0,
        rgb: Arc::new(RgbImage::from_pixel(width, width / 2, image::Rgb(color))),
    };
    let compose = |width| {
        let frames = [frame(80, [16, 32, 64]), frame(width, [128, 0, 0])];
        compose_contact_sheet("test", 0, 2.0, 160, 80, &frames, params, &[])
    };
    let (sheet, w, h) = compose(80);
    assert_eq!((w, h), (80, 40));
    assert_eq!(sheet.get_pixel(10, 56).0, [16, 32, 64]);
    assert_eq!(sheet.get_pixel(90, 56).0, [255; 3]);
    assert_eq!(sheet.get_pixel(92, 56).0, [128, 0, 0]);
    assert_eq!(compose(160).0, sheet);
}

// Хешируем только после BatchComplete. В течение генерации, как и в UI,
// все изображения остаются в памяти.
fn fingerprint(frames: &[CapturedFrame], screenshots: &[CapturedFrame], sheet: &RgbImage) -> u64 {
    let mut hash = DefaultHasher::new();
    for frame in frames.iter().chain(screenshots) {
        frame.timestamp.to_bits().hash(&mut hash);
        frame.rgb.dimensions().hash(&mut hash);
        hash.write(frame.rgb.as_raw());
    }
    sheet.dimensions().hash(&mut hash);
    hash.write(sheet.as_raw());
    hash.finish()
}

fn load_queue() -> ScreenlistApp {
    let mut app = ScreenlistApp::new();
    app.params.workers = number("SCREENLIST_WORKERS", app.params.workers);
    app.params.frame_count = number("SCREENLIST_FRAMES", app.params.frame_count);
    app.params.screenshot_count = number("SCREENLIST_SHOTS", app.params.screenshot_count);
    app.params.turbo_keyframe = number("SCREENLIST_TURBO", 1) != 0;
    let input = env::var_os("SCREENLIST_INPUT").expect("SCREENLIST_INPUT");
    let load = Instant::now();
    app.add_video_paths(vec![input.into()]);
    eprintln!("load_ms={:.3}", load.elapsed().as_secs_f64() * 1000.0);
    let count = app.videos.len();
    assert!(count > 0, "{}", app.status_line);
    assert_eq!(count, number("SCREENLIST_EXPECT", count));
    assert!((1..=120).contains(&app.params.frame_count));
    assert!(app.params.screenshot_count <= 10);
    app
}

#[test]
#[ignore = "requires SCREENLIST_INPUT pointing to a local video or directory"]
fn generation() {
    let mut app = load_queue();
    let count = app.videos.len();
    let runs = number("SCREENLIST_RUNS", 1).max(1);
    let mut timings = Vec::with_capacity(runs);
    let mut reference = None;
    for run in 1..=runs {
        let mut results = Vec::with_capacity(count);
        app.start_generation((0..count).collect());
        let (time, p, e) = loop {
            match app.rx.recv_timeout(Duration::from_secs(300)).unwrap() {
                WorkerMsg::VideoFinished {
                    video_idx,
                    frames,
                    screenshots,
                    sheet,
                    ..
                } => {
                    results.push((video_idx, frames, screenshots, sheet));
                }
                WorkerMsg::VideoError { video_idx, error } => panic!("video {video_idx}: {error}"),
                WorkerMsg::BatchComplete {
                    total_elapsed,
                    total_p_frames,
                    total_e_frames,
                } => {
                    break (total_elapsed, total_p_frames, total_e_frames);
                }
                _ => {}
            }
        };
        app.is_processing = false;
        assert_eq!(results.len(), count);
        if app.topology.is_hybrid() {
            assert_eq!(
                p + e,
                count * (app.params.frame_count + app.params.screenshot_count)
            );
        }
        results.sort_unstable_by_key(|part| part.0);
        let mut hash = DefaultHasher::new();
        for (index, (video_idx, frames, screenshots, sheet)) in results.iter().enumerate() {
            assert_eq!(*video_idx, index);
            assert_eq!(frames.len(), app.params.frame_count);
            assert_eq!(screenshots.len(), app.params.screenshot_count);
            assert_eq!(sheet.width(), app.params.grid_width);
            for group in [frames, screenshots] {
                assert!(group.windows(2).all(|w| w[0].timestamp <= w[1].timestamp));
            }
            fingerprint(frames, screenshots, sheet).hash(&mut hash);
        }
        let digest = hash.finish();
        assert_eq!(*reference.get_or_insert(digest), digest, "run {run}");
        let ms = time.as_secs_f64() * 1000.0;
        timings.push(ms);
        eprintln!("run={run} videos={count} p={p} e={e} ms={ms:.3} digest={digest:016x}");
    }
    report_repeats(&mut timings);
}

// Повторное нажатие «Генерировать» заменяет предыдущие результаты по одному
// видео. Освобождение всей очереди между прогонами скрывает задержки на Windows.
#[test]
#[ignore = "requires SCREENLIST_INPUT pointing to a local video or directory"]
fn regeneration() {
    let mut app = load_queue();
    let count = app.videos.len();
    let indices: Vec<_> = (0..count).collect();
    let ctx = egui::Context::default();
    let runs = number("SCREENLIST_RUNS", 11).max(2);
    let mut timings = Vec::with_capacity(runs);
    let mut reference = None;

    for run in 1..=runs {
        let started = Instant::now();
        app.start_generation(indices.clone());
        while app.is_processing {
            assert!(
                started.elapsed() < Duration::from_secs(300),
                "run {run} timed out"
            );
            std::thread::sleep(Duration::from_millis(16));
            let input = egui::RawInput {
                max_texture_side: Some(16384),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| app.poll_worker_messages(ctx));
        }
        let ms = app.last_elapsed.unwrap().as_secs_f64() * 1000.0;
        assert_eq!(app.batch_done_videos, count);
        assert_eq!(app.batch_error_count, 0, "{:?}", app.last_batch_error);
        let mut hash = DefaultHasher::new();
        for video in &app.videos {
            assert!(matches!(video.status, VideoStatus::Done(_)));
            assert_eq!(video.frames.len(), app.params.frame_count);
            assert_eq!(video.screenshots.len(), app.params.screenshot_count);
            let sheet = video.sheet_image.as_deref().unwrap();
            fingerprint(&video.frames, &video.screenshots, sheet).hash(&mut hash);
        }
        let digest = hash.finish();
        assert_eq!(*reference.get_or_insert(digest), digest, "run {run}");
        timings.push(ms);
        eprintln!("run={run} videos={count} ms={ms:.3} digest={digest:016x}");
    }
    report_repeats(&mut timings);
}

fn report_repeats(timings: &mut [f64]) {
    if timings.len() > 1 {
        let warm = &mut timings[1..];
        warm.sort_by(f64::total_cmp);
        let n = warm.len();
        let median = (warm[(n - 1) / 2] + warm[n / 2]) * 0.5;
        eprintln!(
            "warm_runs={n} median_ms={median:.3} min_ms={:.3} max_ms={:.3}",
            warm[0],
            warm[n - 1]
        );
    }
}
