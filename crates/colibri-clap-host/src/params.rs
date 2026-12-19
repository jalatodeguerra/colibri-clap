//! What a plugin says of itself and its parameters, as the host layer keeps it: the descriptor,
//! and the table of parameters with their dense indices and CLAP ids.
//!
//! Colibri code numbers its parameters densely from 0 (`ParamInfo.id`): that is the index into
//! `ParamValues`, into the out-event flags and in the events compiled code sees. The id CLAP
//! shows the host is `ParamInfo.clap_id`, the dense index when the plugin gives none. A plugin
//! that gives sparse or repeated indices is refused when it loads.

use std::collections::HashMap;

/// `ParamInfo.flags`: the host may automate the parameter.
pub const AUTOMATABLE: u32 = 1;
/// The parameter takes whole numbers.
pub const STEPPED: u32 = 2;
/// The host does not show the parameter.
pub const HIDDEN: u32 = 4;
/// The plugin sets the parameter; the host does not.
pub const READONLY: u32 = 8;

/// The numbers `clap.host_param_numbers` returns for one parameter.
pub const NUMBERS_PER_PARAM: usize = 6;

/// What a plugin tells the host about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub url: String,
    pub version: String,
    pub description: String,
    pub features: Vec<String>,
}

impl Descriptor {
    /// From the list `clap.host_descriptor` returns: id, name, vendor, url, version, description
    /// and then the features.
    pub fn from_list(list: &[String]) -> Result<Descriptor, String> {
        let [id, name, vendor, url, version, description, features @ ..] = list else {
            return Err(format!(
                "the plugin's descriptor has {} fields, expected at least 6",
                list.len()
            ));
        };
        if id.is_empty() {
            return Err("the plugin's descriptor has an empty id".to_string());
        }
        for text in list {
            if text.contains('\0') {
                return Err("a text of the plugin's descriptor holds a NUL".to_string());
            }
        }
        Ok(Descriptor {
            id: id.clone(),
            name: name.clone(),
            vendor: vendor.clone(),
            url: url.clone(),
            version: version.clone(),
            description: description.clone(),
            features: features.to_vec(),
        })
    }
}

/// One parameter.
#[derive(Clone, Debug, PartialEq)]
pub struct ParamDesc {
    pub clap_id: u32,
    pub name: String,
    pub module: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub flags: u32,
}

/// The parameters of a plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct ParamTable {
    pub params: Vec<ParamDesc>,
    by_clap: HashMap<u32, usize>,
}

impl ParamTable {
    /// From `clap.host_param_numbers` (six numbers per parameter: id, min, max, default, flags,
    /// clap_id) and `clap.host_param_names` (name and module per parameter).
    pub fn from_lists(numbers: &[f64], names: &[String]) -> Result<ParamTable, String> {
        let n = numbers.len() / NUMBERS_PER_PARAM;
        if numbers.len() != n * NUMBERS_PER_PARAM || names.len() != n * 2 {
            return Err("the plugin's parameter lists do not agree".to_string());
        }
        let mut params = Vec::with_capacity(n);
        let mut by_clap = HashMap::new();
        for i in 0..n {
            let nums = &numbers[i * NUMBERS_PER_PARAM..(i + 1) * NUMBERS_PER_PARAM];
            let [id, min, max, default, flags, clap_id] =
                [nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]];
            let name = &names[i * 2];
            if id != i as f64 {
                return Err(format!(
                    "parameter {name:?} has id {id}, but the ids must be 0, 1, 2, ... in the order of the list (this is parameter {i})"
                ));
            }
            if !(min.is_finite() && max.is_finite() && default.is_finite()) || min > max {
                return Err(format!(
                    "parameter {name:?} has the range {min} to {max} and the default {default}"
                ));
            }
            if default < min || default > max {
                return Err(format!(
                    "the default {default} of parameter {name:?} is outside {min} to {max}"
                ));
            }
            let clap = if clap_id < 0.0 { id } else { clap_id };
            if clap.fract() != 0.0 || clap >= f64::from(u32::MAX) {
                return Err(format!("parameter {name:?} has the CLAP id {clap_id}"));
            }
            let clap = clap as u32;
            if by_clap.insert(clap, i).is_some() {
                return Err(format!("two parameters have the CLAP id {clap}"));
            }
            if name.contains('\0') || names[i * 2 + 1].contains('\0') {
                return Err(format!("the name of parameter {i} holds a NUL"));
            }
            params.push(ParamDesc {
                clap_id: clap,
                name: name.clone(),
                module: names[i * 2 + 1].clone(),
                min,
                max,
                default,
                flags: flags as u32,
            });
        }
        Ok(ParamTable { params, by_clap })
    }

    pub fn len(&self) -> usize {
        self.params.len()
    }

    pub fn is_empty(&self) -> bool {
        self.params.is_empty()
    }

    /// The dense index of the parameter CLAP knows as `clap_id`.
    pub fn index_of(&self, clap_id: u32) -> Option<usize> {
        self.by_clap.get(&clap_id).copied()
    }

    /// The default values, in index order.
    pub fn defaults(&self) -> Vec<f64> {
        self.params.iter().map(|p| p.default).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_descriptor_needs_its_six_fields() {
        let d = Descriptor::from_list(&names(&[
            "a.b",
            "N",
            "V",
            "U",
            "1",
            "D",
            "audio-effect",
            "stereo",
        ]))
        .unwrap();
        assert_eq!(d.id, "a.b");
        assert_eq!(d.features, vec!["audio-effect", "stereo"]);
        assert!(Descriptor::from_list(&names(&["a", "b"])).is_err());
        assert!(Descriptor::from_list(&names(&["", "N", "V", "U", "1", "D"])).is_err());
        assert!(Descriptor::from_list(&names(&["a\0", "N", "V", "U", "1", "D"])).is_err());
    }

    #[test]
    fn dense_parameters_make_a_table() {
        let t = ParamTable::from_lists(
            &[
                0.0, -60.0, 12.0, 0.0, 1.0, -1.0, 1.0, 0.0, 1.0, 0.5, 3.0, 40.0,
            ],
            &names(&["Gain", "", "Mix", "fx"]),
        )
        .unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t.params[0].clap_id, 0);
        assert_eq!(t.params[1].clap_id, 40);
        assert_eq!(t.index_of(40), Some(1));
        assert_eq!(t.index_of(1), None);
        assert_eq!(t.defaults(), vec![0.0, 0.5]);
        assert_eq!(t.params[1].module, "fx");
        assert_eq!(t.params[1].flags, AUTOMATABLE | STEPPED);
    }

    #[test]
    fn sparse_repeated_and_bad_parameters_are_refused() {
        let one = |id: f64, min: f64, max: f64, def: f64, clap: f64| {
            ParamTable::from_lists(&[id, min, max, def, 0.0, clap], &names(&["P", ""]))
        };
        assert!(one(0.0, 0.0, 1.0, 0.5, -1.0).is_ok());
        assert!(one(1.0, 0.0, 1.0, 0.5, -1.0).is_err(), "sparse");
        assert!(one(0.0, 1.0, 0.0, 0.5, -1.0).is_err(), "min over max");
        assert!(one(0.0, 0.0, 1.0, 2.0, -1.0).is_err(), "default outside");
        assert!(one(0.0, 0.0, f64::NAN, 0.0, -1.0).is_err(), "nan");
        assert!(one(0.0, 0.0, 1.0, 0.5, 1.5).is_err(), "fraction id");
        let twice = ParamTable::from_lists(
            &[0.0, 0.0, 1.0, 0.0, 0.0, 7.0, 1.0, 0.0, 1.0, 0.0, 0.0, 7.0],
            &names(&["A", "", "B", ""]),
        );
        assert!(twice.unwrap_err().contains("CLAP id 7"));
        assert!(ParamTable::from_lists(&[0.0; 5], &names(&["A", ""])).is_err());
        assert!(ParamTable::from_lists(&[0.0; 6], &names(&["A"])).is_err());
    }

    #[test]
    fn no_parameters_is_a_table() {
        let t = ParamTable::from_lists(&[], &[]).unwrap();
        assert!(t.is_empty());
    }
}
