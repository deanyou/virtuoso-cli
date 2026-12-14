use std::time::{Duration, Instant};
use virtuoso_cli::daemon::{EvalChannel, StdoutEvalChannel};

#[test]
#[ignore = "measurement only; run with --ignored --nocapture"]
fn callback_latency() {
    let dir = tempfile::tempdir().unwrap();
    let mut ch = StdoutEvalChannel::with_dir(12345, dir.path().to_owned());
    for delay in [500, 2500, 12000, 50000] {
        let mut times = Vec::new();
        for _ in 0..30 {
            let data = ch.data_file();
            let done = ch.done_file();
            let producer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_micros(delay));
                std::fs::write(data, b"42").unwrap();
                std::fs::write(done, b"").unwrap();
            });
            let start = Instant::now();
            assert_eq!(ch.wait_for_callback(1).unwrap().unwrap(), b"42");
            times.push(start.elapsed().as_micros());
            producer.join().unwrap();
        }
        times.sort_unstable();
        println!(
            "delay_us={delay} median_us={} p95_us={}",
            times[14], times[28]
        );
    }
}

#[test]
fn timeout_does_not_consume_a_late_completion() {
    let dir = tempfile::tempdir().unwrap();
    let mut ch = StdoutEvalChannel::with_dir(12345, dir.path().to_owned());
    std::fs::write(ch.data_file(), b"42\x1e").unwrap();
    std::fs::write(ch.done_file(), b"").unwrap();
    assert_eq!(ch.wait_for_callback(0).unwrap(), None);
    assert_eq!(ch.wait_for_callback(1).unwrap().unwrap(), b"42");
    assert!(!ch.done_file().exists());
    assert!(!ch.data_file().exists());
}

#[test]
fn marker_before_data_retries_until_readable() {
    let dir = tempfile::tempdir().unwrap();
    let mut ch = StdoutEvalChannel::with_dir(12345, dir.path().to_owned());
    std::fs::write(ch.done_file(), b"").unwrap();
    let data = ch.data_file();
    let producer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(13));
        let tmp = data.with_extension("tmp");
        std::fs::write(&tmp, b"late").unwrap();
        std::fs::rename(tmp, data).unwrap();
    });
    assert_eq!(ch.wait_for_callback(1).unwrap().unwrap(), b"late");
    producer.join().unwrap();
}
