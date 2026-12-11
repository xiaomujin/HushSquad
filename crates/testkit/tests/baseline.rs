//! P3-5 的自动闸门：离线回归基线。
//!
//! 基线存的是**确定性指标**（输出 RMS、包长、VAD 均值、算法延迟、热路径分配），不是 wav。
//! 任何一项超差都说明 DSP / 编码 / 链路被改动过——要么是 bug，要么是有意改动后忘了重新生成基线。
//!
//! 有意改动后重新生成：
//! `cargo run -p testkit -- baseline --out testdata/baseline.json`

use testkit::baseline::{Baseline, collect_synthetic, compare};

fn checked_in() -> Baseline {
    serde_json::from_str(include_str!("../../../testdata/baseline.json"))
        .expect("基线 JSON 解析失败")
}

#[test]
fn metrics_match_the_checked_in_baseline() {
    let baseline = checked_in();
    let current = collect_synthetic().expect("采集当前指标失败");
    let violations = compare(&baseline, &current);
    assert!(
        violations.is_empty(),
        "离线回归基线超差 {} 项（若是有意改动，请重新生成基线）：\n{}",
        violations.len(),
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn both_sides_must_have_the_complete_case_matrix_and_exact_frame_count() {
    let expected = checked_in();
    let mut malformed = expected.clone();
    malformed.frames -= 1;
    malformed.cases.pop();
    malformed.cases.push(malformed.cases[0].clone());
    let mut unknown = malformed.cases[0].clone();
    unknown.chain = "unknown".to_owned();
    malformed.cases.push(unknown);

    for (baseline, current) in [(&expected, &malformed), (&malformed, &expected)] {
        let violations = compare(baseline, current);
        for metric in ["frames", "missing", "duplicate", "unexpected"] {
            assert!(
                violations.iter().any(|item| item.metric == metric),
                "{metric}"
            );
        }
    }
}

#[test]
fn equal_invalid_metadata_or_metrics_are_still_rejected() {
    let mut malformed = checked_in();
    malformed.version += 1;
    malformed.cases[0].rms_dbfs = f64::NAN;
    malformed.cases[0].packet_bytes_mean = f64::INFINITY;
    malformed.cases[0].vad_mean = f64::NEG_INFINITY;
    malformed.cases[0].algorithm_ms = f64::NAN;
    let violations = compare(&malformed, &malformed);
    for metric in [
        "version",
        "rms_dbfs",
        "packet_bytes_mean",
        "vad_mean",
        "algorithm_ms",
    ] {
        assert_eq!(
            violations
                .iter()
                .filter(|item| item.metric == metric)
                .count(),
            2,
            "{metric}"
        );
    }
}
