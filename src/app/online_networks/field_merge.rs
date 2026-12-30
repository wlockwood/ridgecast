//! Three-way merge of the shared fields of one stable site identity.

use super::conflict::Choice;
use crate::graph::models::NodeProfile;
use std::collections::{BTreeMap, BTreeSet};

// Keep comparison, copying and the review display on exactly the same fields.
macro_rules! fields {
    ($($group:ident: $label:literal => [$($field:ident),+]),+ $(,)?) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub(super) enum Field {
            $($group,)+
            System,
            Attribute(String),
        }

        impl Field {
            const GROUPS: &[Self] = &[$(Self::$group,)+];
            const DEPENDENT: &[Self] = &[Self::Radio, Self::Height, Self::Aim];

            pub(super) fn label(&self) -> String {
                match self {
                    $(Self::$group => $label.into(),)+
                    Self::System => "Radio system and all inherited overrides".into(),
                    Self::Attribute(key) => format!("Attribute {key:?}"),
                }
            }

            pub(super) fn same(&self, a: &NodeProfile, b: &NodeProfile) -> bool {
                match self {
                    $(Self::$group => $(a.$field == b.$field)&&+,)+
                    Self::System => Self::DEPENDENT.iter().all(|field| field.same(a, b)),
                    Self::Attribute(key) => a.attributes.get(key) == b.attributes.get(key),
                }
            }

            fn copy(&self, to: &mut NodeProfile, from: &NodeProfile) {
                match self {
                    $(Self::$group => { $(to.$field.clone_from(&from.$field);)+ },)+
                    Self::System => Self::DEPENDENT.iter().for_each(|field| field.copy(to, from)),
                    Self::Attribute(key) => match from.attributes.get(key) {
                        Some(value) => { to.attributes.insert(key.clone(), value.clone()); }
                        None => { to.attributes.remove(key); }
                    },
                }
            }

            pub(super) fn display(&self, node: &NodeProfile) -> String {
                match self {
                    $(Self::$group => [
                        $(format!("{} = {}", stringify!($field), serde_json::to_string(&node.$field)
                            .unwrap_or_else(|_| "Unavailable".into()))),+
                    ].join("\n"),)+
                    Self::System => Self::DEPENDENT.iter().map(|field| field.display(node)).collect::<Vec<_>>().join("\n"),
                    Self::Attribute(key) => node.attributes.get(key)
                        .map_or_else(|| "Absent".into(), |value| format!("{value:?}")),
                }
            }
        }
    };
}

fields! {
    Name: "Name" => [name],
    ShortName: "Short name" => [shortname],
    Location: "Location" => [lat, lon],
    Kind: "Site type and icon" => [node_type, marker_icon],
    Enabled: "Enabled" => [enabled],
    Hidden: "Hidden" => [hidden],
    Backbone: "Backbone" => [is_backbone],
    Risks: "Shared risk groups" => [shared_risk_groups],
    Groups: "Group membership" => [groups],
    Radio: "Radio system and overrides" => [
        system_id, repeater, tx_power_dbm, rx_sensitivity_dbm, receiver_noise_figure_db,
        noise_equivalent_bandwidth_hz, equipment_configuration_id, noise_floor_mode,
        measured_noise_floors, antenna_gain_dbi, system_loss_db
    ],
    Height: "Antenna height and reference" => [antenna_height_agl, antenna_height_reference],
    Aim: "Antenna mode, pattern and aim" => [
        antenna_directional, antenna_azimuth_deg, antenna_azimuth_target_id,
        antenna_front_to_back_db, antenna_elevation_deg, antenna_vertical_response, antenna_pattern
    ],
}

pub(super) struct SiteMerge {
    pub(super) automatic: NodeProfile,
    pub(super) conflicts: Vec<Field>,
}

impl SiteMerge {
    // A partially resolved site stays in the draft. Never emit a placeholder value.
    pub(super) fn resolve(
        &self,
        mine: &NodeProfile,
        choices: Option<&BTreeMap<Field, Choice>>,
    ) -> Option<NodeProfile> {
        let mut result = self.automatic.clone();
        for field in &self.conflicts {
            if choices?.get(field)? == &Choice::Mine {
                field.copy(&mut result, mine);
            }
        }
        Some(result)
    }
}

pub(super) fn merge_site(base: &NodeProfile, mine: &NodeProfile, host: &NodeProfile) -> SiteMerge {
    let mut automatic = host.clone();
    let mut conflicts = Vec::new();
    let keys: BTreeSet<_> = [base, mine, host]
        .into_iter()
        .flat_map(|site| site.attributes.keys())
        .collect();
    let attributes = keys.into_iter().cloned().map(Field::Attribute);
    // Changing assignment can change the meaning of inherited height and
    // aim values. Compare all overrides together across different systems.
    let reassigned = mine.system_id != host.system_id;
    let groups = Field::GROUPS
        .iter()
        .filter(|field| !reassigned || !Field::DEPENDENT.contains(field))
        .cloned()
        .chain(reassigned.then_some(Field::System));
    for field in groups.chain(attributes) {
        if field.same(mine, base) || field.same(mine, host) {
            continue;
        }
        if field.same(host, base) {
            field.copy(&mut automatic, mine);
        } else {
            conflicts.push(field);
        }
    }
    // Refresh checks use binary search, including the per-attribute keys.
    debug_assert!(conflicts.is_sorted());
    SiteMerge {
        automatic,
        conflicts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_three_way_fields_require_whole_coordinates_aim_and_radio() {
        let base = NodeProfile::default();
        let mine = NodeProfile {
            lat: 23.,
            antenna_azimuth_target_id: Some(3),
            system_id: Some("test".into()),
            ..base.clone()
        };
        let host = NodeProfile {
            lon: 37.,
            antenna_directional: Some(false),
            tx_power_dbm: Some(12.),
            ..base.clone()
        };
        let merge = merge_site(&base, &mine, &host);
        assert!(merge.resolve(&mine, None).is_none());
        let mut choices = BTreeMap::from([(Field::Location, Choice::Mine)]);
        assert!(merge.resolve(&mine, Some(&choices)).is_none());
        choices.insert(Field::System, Choice::Host);
        let result = merge.resolve(&mine, Some(&choices)).unwrap();
        assert_eq!((result.lat, result.lon), (23., base.lon));
        assert_eq!(
            (result.antenna_azimuth_target_id, result.antenna_directional),
            (None, Some(false))
        );
        assert_eq!((result.system_id, result.tx_power_dbm), (None, Some(12.)));
        let mine = NodeProfile {
            system_id: None,
            ..mine
        };
        let merge = merge_site(&base, &mine, &host);
        assert!(merge.resolve(&mine, Some(&choices)).is_none());
        choices.insert(Field::Aim, Choice::Mine);
        let result = merge.resolve(&mine, Some(&choices)).unwrap();
        assert_eq!(result.antenna_azimuth_target_id, Some(3));
        assert_eq!(result.antenna_directional, None);
        assert_eq!(result.tx_power_dbm, Some(12.));
    }

    #[test]
    fn online_three_way_fields_merge_each_attribute_including_removals() {
        let mut base = NodeProfile::default();
        base.attributes.insert("remove".into(), "old".into());
        base.attributes.insert("conflict".into(), "old".into());
        let mut mine = base.clone();
        mine.attributes = [("draft".into(), "a".into())].into();
        let mut host = base.clone();
        host.attributes.insert("host".into(), "b".into());
        host.attributes.insert("conflict".into(), "new".into());
        let merge = merge_site(&base, &mine, &host);
        assert!(merge.resolve(&mine, None).is_none());
        let choices = [(Field::Attribute("conflict".into()), Choice::Mine)].into();
        let result = merge.resolve(&mine, Some(&choices)).unwrap();
        assert_eq!(
            result.attributes,
            [("draft".into(), "a".into()), ("host".into(), "b".into())].into()
        );
        assert_eq!(
            merge_site(&base, &mine, &mine).resolve(&mine, None),
            Some(mine)
        );
    }
}
