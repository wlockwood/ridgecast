//! CHIRP generic CSV. The subscriber listens on the repeater's output and
//! transmits on its input. Generic CSV lacks digital access-code columns.
use super::{Access, Repeater};
use crate::{
    export_job::ExportControl,
    graph::{models::NodeType, routing::MeshNetwork},
};

const HEADER: [&str; 21] = [
    "Location",
    "Name",
    "Frequency",
    "Duplex",
    "Offset",
    "Tone",
    "rToneFreq",
    "cToneFreq",
    "DtcsCode",
    "DtcsPolarity",
    "RxDtcsCode",
    "CrossMode",
    "Mode",
    "TStep",
    "Skip",
    "Power",
    "Comment",
    "URCALL",
    "RPT1CALL",
    "RPT2CALL",
    "DVCODE",
];

fn row(location: usize, name: &str, channel: Repeater) -> [String; 21] {
    let duplex = match channel.input_hz.cmp(&channel.output_hz) {
        std::cmp::Ordering::Greater => "+",
        std::cmp::Ordering::Less => "-",
        std::cmp::Ordering::Equal => "",
    };
    let mut tone = "88.5".to_string();
    let mut code = "023".to_string();
    let mut mode = "FM";
    let signal = match channel.access {
        Access::Open => "",
        Access::Ctcss(t) => {
            tone = format!("{:.1}", f64::from(t) / 10.);
            "Tone"
        }
        Access::Dcs(d) => {
            code = format!("{d:03}");
            "DTCS"
        }
        Access::Dmr(_) => {
            mode = "DMR";
            ""
        }
        Access::P25(_) => {
            mode = "P25";
            ""
        }
    };
    let mut label: String = name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    // Some recipients open CSV in a spreadsheet before using CHIRP.
    if label.trim_start().starts_with(['=', '+', '-', '@']) {
        label.insert(0, '\'');
    }
    [
        location.to_string(),
        label,
        format!("{:.6}", channel.output_mhz()),
        duplex.into(),
        format!(
            "{:.6}",
            channel.input_hz.abs_diff(channel.output_hz) as f64 / 1e6
        ),
        signal.into(),
        tone.clone(),
        tone,
        code.clone(),
        "NN".into(),
        code,
        "Tone->Tone".into(),
        mode.into(),
        "5.00".into(),
        String::new(),
        String::new(),
        channel.access.label(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
    ]
}

pub fn write(
    path: &std::path::Path,
    mesh: &MeshNetwork,
    control: &ExportControl,
) -> Result<usize, String> {
    let mut records = Vec::new();
    for node in mesh.nodes() {
        control.check()?;
        if node.enabled
            && node.node_type != NodeType::Marker
            && let Some(repeater) = node.repeater_record(mesh)
        {
            repeater.validate()?;
            if records.len() >= 999 {
                return Err("CHIRP export supports at most 999 active repeaters. Disable unneeded entries first.".into());
            }
            records.push((node, repeater));
        }
    }
    if records.is_empty() {
        return Err("No enabled repeaters to export.".into());
    }
    records.sort_unstable_by_key(|(n, _)| n.id);
    control.publish_file(path, true, |temp| {
        let mut writer = csv::Writer::from_path(temp).map_err(|e| e.to_string())?;
        writer.write_record(HEADER).map_err(|e| e.to_string())?;
        for (index, (node, record)) in records.iter().enumerate() {
            control.check()?;
            let name = if node.name.is_empty() {
                format!("Node {}", node.id)
            } else {
                node.name.chars().take(128).collect()
            };
            writer
                .write_record(row(index + 1, &name, *record))
                .map_err(|e| e.to_string())?;
        }
        writer.flush().map_err(|e| e.to_string())
    })?;
    Ok(records.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::{NodeProfile, SystemProfile};
    #[test]
    fn subscriber_shift_tones_and_digital_comments_match_generic_csv() {
        let mut channel = Repeater {
            output_hz: 146940000,
            input_hz: 146340000,
            access: Access::Ctcss(885),
        };
        let record = row(1, "=site", channel);
        assert_eq!(
            &record[..7],
            ["1", "'=site", "146.940000", "-", "0.600000", "Tone", "88.5"]
        );
        channel.input_hz = 147540000;
        channel.access = Access::Dcs(23);
        let record = row(2, "n", channel);
        assert_eq!(&record[3..6], ["+", "0.600000", "DTCS"]);
        assert_eq!(record[8], "023");
        channel.access = Access::P25(0x293);
        let record = row(3, "n", channel);
        assert_eq!(record[12], "P25");
        assert_eq!(record[16], "P25 NAC 293");
    }

    #[test]
    fn export_uses_system_and_override_and_keeps_previous_file_on_cancel() {
        let mut mesh = MeshNetwork::new();
        let channel = Repeater {
            output_hz: 440000000,
            input_hz: 445000000,
            access: Access::Open,
        };
        mesh.add_system(SystemProfile {
            id: "test".into(),
            repeater: Some(channel),
            ..Default::default()
        });
        for id in [2, 1, 3] {
            mesh.add_node(NodeProfile {
                id,
                system_id: Some("test".into()),
                enabled: id != 3,
                name: format!("Tower, {id}"),
                repeater: (id == 2).then_some(Repeater {
                    access: Access::Dmr(7),
                    ..channel
                }),
                ..Default::default()
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.csv");
        let control = ExportControl::default();
        assert_eq!(write(&path, &mesh, &control).unwrap(), 2);
        let bytes = std::fs::read(&path).unwrap();
        let mut csv = csv::Reader::from_reader(bytes.as_slice());
        assert!(csv.headers().unwrap().iter().eq(HEADER));
        let records = csv.records().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(&records[0][1], "Tower, 1");
        assert_eq!(&records[1][16], "DMR CC 7");
        control.cancel();
        assert!(write(&path, &mesh, &control).is_err());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
}
