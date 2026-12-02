use super::*;

#[test]
fn connection_phase_and_quic_rtt_drive_color_and_details() {
    let now = Instant::now();
    let stats = tau_net::quic::Stats::default();
    let mut health = Health::default();
    assert_eq!(health.color(), RED);
    health.attempt(1, now);
    assert_eq!(health.color(), ORANGE);
    let detail = health.details("", &stats, now + Duration::from_secs(1));
    assert!(detail.contains("Attempt #1"));
    health.disconnected(false);
    health.retry_scheduled(now + Duration::from_secs(1));
    assert_eq!(health.color(), RED);
    let detail = health.details("Connection refused", &stats, now + Duration::from_millis(100));
    assert!(detail.contains("Next attempt in: 900 ms"));
    assert!(detail.contains("Connection refused"));

    health.connected();
    assert_eq!(health.color(), GREEN);
    for (ms, expected) in [(42, GREEN), (800, GREEN), (801, YELLOW), (1001, ORANGE), (3001, RED)] {
        health.rtt(ms);
        assert_eq!(health.color(), expected, "{ms}ms");
    }
    health.rtt(42);
    let detail = health.details("Connected", &stats, now);
    assert!(detail.contains("QUIC · connected"));
    assert!(detail.contains("42 ms"));
    health.disconnected(true);
    assert_eq!(health.phase, Phase::Blocked);
    assert_eq!(health.color(), RED);
}
