//! The CLAP entry: reads the program the plugin was built from, answers the factory with its
//! descriptor, and makes an instance (a Vm and an audio processor) for each plugin the host
//! creates. [`entry!`](crate::entry!) exports it from a plugin cdylib.

use std::ffi::{CStr, CString};
use std::marker::PhantomData;
use std::sync::Arc;

use clack_plugin::entry::prelude::*;
use clack_plugin::factory::plugin::{PluginFactoryImpl, PluginFactoryWrapper};
use clack_plugin::host::HostInfo;
use clack_plugin::plugin::{PluginDescriptor, PluginInstance};
use colibri_pack::Pack;

use crate::params::Descriptor;
use crate::plugin::{ColibriPlugin, ObjectSource};
use crate::program::{Program, vm_of_pack};

/// The program packed into the plugin file.
pub struct LoadedPack {
    pub pack: Pack,
    /// What the object's program hash was made from.
    pub program_bytes: Vec<u8>,
}

/// The hash text of the bindings of the `clap` package: the key, the package, how the crate is
/// named (a path, as written in the manifest), no features, default features. The `colibri
/// build --lib --runner` of the plugin refuses a runner that does not hold this marker.
pub const BINDINGS_TEXT: &str = "clap_native\0colibri-clap-native\0path\0native/\0\0true\n";

/// `\x01colibri-bindings=<16 hex digits>\x02` for [`BINDINGS_TEXT`].
pub const BINDINGS_MARKER: [u8; 35] = bindings_marker(BINDINGS_TEXT.as_bytes());

const fn bindings_marker(text: &[u8]) -> [u8; 35] {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < text.len() {
        hash ^= text[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    let prefix = b"\x01colibri-bindings=";
    let mut out = [0u8; 35];
    let mut k = 0;
    while k < prefix.len() {
        out[k] = prefix[k];
        k += 1;
    }
    let hex = b"0123456789abcdef";
    let mut d = 0;
    while d < 16 {
        out[k + d] = hex[((hash >> (60 - 4 * d)) & 0xf) as usize];
        d += 1;
    }
    out[34] = 0x02;
    out
}

fn read_pack(bundle: Option<&CStr>) -> Result<LoadedPack, String> {
    // Keeps the version marker `colibri build --lib` looks for.
    std::hint::black_box(colibri_pack::marker::own_version());
    // The library knows where it is loaded from; the host's path is the fallback.
    let found = match colibri_pack::read_this_library() {
        Ok(Some(found)) => Some(found),
        _ => match bundle.and_then(|b| b.to_str().ok()) {
            Some(path) => colibri_pack::read_path(std::path::Path::new(path))?,
            None => None,
        },
    };
    let (pack, _assets) = found.ok_or_else(|| "the plugin file holds no program".to_string())?;
    let program_bytes = pack.program_bytes()?;
    Ok(LoadedPack {
        pack,
        program_bytes,
    })
}

struct Factory<S> {
    descriptor: PluginDescriptor,
    pack: Arc<LoadedPack>,
    _s: PhantomData<fn() -> S>,
}

fn clap_descriptor(d: &Descriptor) -> PluginDescriptor {
    let features: Vec<CString> = d
        .features
        .iter()
        .filter_map(|f| CString::new(f.as_str()).ok())
        .collect();
    PluginDescriptor::new(&d.id, &d.name)
        .with_vendor(&d.vendor)
        .with_url(&d.url)
        .with_version(&d.version)
        .with_description(&d.description)
        .with_features(features.iter().map(|c| c.as_c_str()))
}

impl<S: ObjectSource> PluginFactoryImpl for Factory<S> {
    fn plugin_count(&self) -> u32 {
        1
    }

    fn plugin_descriptor(&self, index: u32) -> Option<&PluginDescriptor> {
        (index == 0).then_some(&self.descriptor)
    }

    fn create_plugin<'a>(
        &'a self,
        host_info: HostInfo<'a>,
        plugin_id: &CStr,
    ) -> Option<PluginInstance<'a>> {
        if self.descriptor.id() != Some(plugin_id) {
            return None;
        }
        Some(ColibriPlugin::<S>::create(
            host_info,
            &self.descriptor,
            Arc::clone(&self.pack),
        ))
    }
}

/// The entry of a plugin file; `S` says where its compiled code is.
pub struct ClapEntry<S: ObjectSource> {
    factory: PluginFactoryWrapper<Factory<S>>,
}

impl<S: ObjectSource> Entry for ClapEntry<S> {
    fn new(bundle: Option<&CStr>) -> Result<Self, EntryLoadError> {
        let pack = read_pack(bundle).map_err(|e| {
            eprintln!("colibri-clap: {e}");
            EntryLoadError
        })?;
        // The descriptor is the program's: run it once to read it, and let that Vm go.
        let descriptor = vm_of_pack(&pack.pack)
            .and_then(|vm| Program::new(vm, pack.program_bytes.clone()))
            .map(|p| p.descriptor.clone())
            .map_err(|e| {
                eprintln!("colibri-clap: {e}");
                EntryLoadError
            })?;
        Ok(ClapEntry {
            factory: PluginFactoryWrapper::new(Factory {
                descriptor: clap_descriptor(&descriptor),
                pack: Arc::new(pack),
                _s: PhantomData,
            }),
        })
    }

    fn declare_factories<'a>(&'a self, builder: &mut EntryFactories<'a>) {
        builder.register_factory(&self.factory);
    }
}

/// Exports the CLAP entry of a plugin. The cdylib that `colibri-clap build` generates holds
/// exactly this call, and links the object `colibri build-rt` made (the `colibri_object` symbol).
#[macro_export]
macro_rules! entry {
    () => {
        unsafe extern "C" {
            static colibri_object: u8;
        }

        #[doc(hidden)]
        pub struct __ColibriObject;

        impl $crate::ObjectSource for __ColibriObject {
            fn object() -> *const u8 {
                &raw const colibri_object
            }
        }

        /// Tells `colibri build --lib --runner` which bindings this library holds.
        #[used]
        static __COLIBRI_BINDINGS_MARKER: [u8; 35] = $crate::BINDINGS_MARKER;

        $crate::clack_plugin::clack_export_entry!($crate::ClapEntry<__ColibriObject>);
    };
}
