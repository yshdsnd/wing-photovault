use super::*;

#[test]
fn renders_valid_xml_escaped_svg_and_handles_empty_input() {
    let empty = render_timeline_svg(&TimelineSvgInput {
        title: "Empty <Test> & \"Quotes\"".into(),
        subtitle: "0 assets".into(),
        ..Default::default()
    });
    assert!(empty.starts_with("<svg "));
    assert!(empty.trim_end().ends_with("</svg>"));
    assert!(empty.contains("Empty &lt;Test&gt; &amp; &quot;Quotes&quot;"));
    assert!(!empty.contains("<Test>"));

    let populated = render_timeline_svg(&TimelineSvgInput {
        title: "Camera History".into(),
        subtitle: "100 assets".into(),
        cameras: vec![TimelineBar {
            name: "Canon EOS R5m2".into(),
            first_date: "2024-10-28".into(),
            last_date: "2026-11-22".into(),
            shots: 73_074,
            active_days: 58,
        }],
        lenses: vec![TimelineBar {
            name: "RF100-500mm F4.5-7.1 L IS USM".into(),
            first_date: "2021-09-18".into(),
            last_date: "2026-11-03".into(),
            shots: 64_862,
            active_days: 57,
        }],
        extenders: vec![TimelineBar {
            name: "EXTENDER RF1.4x".into(),
            first_date: "2021-09-19".into(),
            last_date: "2025-09-21".into(),
            shots: 5_843,
            active_days: 9,
        }],
        annual: vec![
            AnnualBar { year: 2024, shots: 28_877 },
            AnnualBar { year: 2025, shots: 32_832 },
        ],
    });
    assert!(populated.contains("EXTENDERS (1)"));
    assert!(populated.contains("73,074"));
    assert!(populated.contains("32.8k"));
}
