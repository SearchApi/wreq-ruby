use ::serde::Deserialize;
use magnus::{Error, Module, Object, RModule, Ruby, Value, function, method, typed_data::Obj};
use wreq::IntoEmulation;

use crate::options::{NativeOption, Options};

/// Keyword arguments accepted by `Wreq::Emulation.new`.
#[derive(Default, Deserialize)]
struct Builder {
    /// The browser profile to emulate.
    #[serde(default)]
    profile: NativeOption<Obj<Profile>>,

    /// The operating-system profile to emulate.
    #[serde(default)]
    platform: NativeOption<Obj<Platform>>,

    /// Whether HTTP/2 settings are emulated.
    http2: Option<bool>,

    /// Whether browser headers are emulated.
    headers: Option<bool>,
}

// ===== impl Builder =====

impl Builder {
    /// Deserialize and convert one validated emulation options Hash.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` for unknown or duplicate options and `TypeError`
    /// for invalid option values.
    fn from_options(options: Options<'_>) -> Result<Self, Error> {
        let mut builder = options.validate_keys::<Self>()?.deserialize::<Self>()?;
        extract_native_option!(options, builder, profile);
        extract_native_option!(options, builder, platform);
        Ok(builder)
    }
}

// Defines constant registration, `into_ffi`/`from_ffi`, and handlers for
// Ruby's `to_s`, `==`, `eql?`, and `hash` methods.
define_ruby_enum!(
    /// An emulation profile.
    Profile,
    "Wreq::Profile",
    wreq_util::Profile,
    Chrome100,
    Chrome101,
    Chrome104,
    Chrome105,
    Chrome106,
    Chrome107,
    Chrome108,
    Chrome109,
    Chrome110,
    Chrome114,
    Chrome116,
    Chrome117,
    Chrome118,
    Chrome119,
    Chrome120,
    Chrome123,
    Chrome124,
    Chrome126,
    Chrome127,
    Chrome128,
    Chrome129,
    Chrome130,
    Chrome131,
    Chrome132,
    Chrome133,
    Chrome134,
    Chrome135,
    Chrome136,
    Chrome137,
    Chrome138,
    Chrome139,
    Chrome140,
    Chrome141,
    Chrome142,
    Chrome143,
    Chrome144,
    Chrome145,
    Chrome146,
    Chrome147,
    Chrome148,
    Chrome149,
    Chrome150,
    Chrome151,
    Chrome152,
    Chrome153,
    Chrome154,
    Chrome155,
    Chrome156,
    Chrome157,
    Chrome158,
    Chrome159,
    Edge101,
    Edge122,
    Edge127,
    Edge131,
    Edge134,
    Edge135,
    Edge136,
    Edge137,
    Edge138,
    Edge139,
    Edge140,
    Edge141,
    Edge142,
    Edge143,
    Edge144,
    Edge145,
    Edge146,
    Edge147,
    Edge148,
    Edge149,
    Edge150,
    Edge151,
    Edge152,
    Edge153,
    Edge154,
    Edge155,
    Edge156,
    Edge157,
    Edge158,
    Firefox109,
    Firefox117,
    Firefox128,
    Firefox133,
    Firefox135,
    FirefoxPrivate135,
    FirefoxAndroid135,
    Firefox136,
    FirefoxPrivate136,
    Firefox139,
    Firefox142,
    Firefox143,
    Firefox144,
    Firefox145,
    Firefox146,
    Firefox147,
    Firefox148,
    Firefox149,
    Firefox150,
    Firefox151,
    Firefox152,
    Firefox153,
    Firefox154,
    Firefox155,
    Firefox156,
    Firefox157,
    Firefox158,
    Firefox159,
    Firefox160,
    SafariIos17_2,
    SafariIos17_4_1,
    SafariIos16_5,
    Safari15_3,
    Safari15_5,
    Safari15_6_1,
    Safari16,
    Safari16_5,
    Safari17_0,
    Safari17_2_1,
    Safari17_4_1,
    Safari17_5,
    Safari17_6,
    Safari18,
    SafariIPad18,
    Safari18_2,
    Safari18_3,
    Safari18_3_1,
    SafariIos18_1_1,
    Safari18_5,
    Safari26,
    Safari26_1,
    Safari26_2,
    Safari26_3,
    Safari26_4,
    Safari27_0_1,
    Safari27_2,
    SafariIos26,
    SafariIos26_2,
    SafariIos26_6_2,
    SafariIos27_2,
    SafariIPad26,
    SafariIpad26_2,
    OkHttp3_9,
    OkHttp3_11,
    OkHttp3_13,
    OkHttp3_14,
    OkHttp4_9,
    OkHttp4_10,
    OkHttp4_12,
    OkHttp5,
    Opera116,
    Opera117,
    Opera118,
    Opera119,
    Opera120,
    Opera121,
    Opera122,
    Opera123,
    Opera124,
    Opera125,
    Opera126,
    Opera127,
    Opera128,
    Opera129,
    Opera130,
    Opera131,
    Opera132,
    Opera133,
    Opera134,
    Opera135,
    Opera136,
    Opera137,
    Opera138,
    Opera139,
    Opera140,
);

// Defines constant registration, `into_ffi`/`from_ffi`, and handlers for
// Ruby's `to_s`, `to_sym`, `==`, `eql?`, and `hash` methods.
define_ruby_enum!(
    /// An emulation profile for OS.
    Platform,
    "Wreq::Platform",
    wreq_util::Platform,
    symbols:
    Windows => "windows",
    MacOS => "macos",
    Linux => "linux",
    Android => "android",
    IOS => "ios",
);

/// Materialized emulation configuration owned by the Ruby object.
///
/// Clients and requests clone this value rather than regenerating profile settings,
/// preserving configuration-level randomness for the lifetime of the object.
#[derive(Clone)]
#[magnus::wrap(class = "Wreq::Emulation", free_immediately, size)]
pub struct Emulation(pub wreq::Emulation);

// ===== impl Emulation =====

impl Emulation {
    /// Create emulation settings from one optional Hash.
    ///
    /// Unknown keys, non-Hash arguments, and extra positional arguments are
    /// rejected before the native emulation value is built.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` for unknown keys or argument count and
    /// `TypeError` for invalid option values.
    fn new(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        let mut params = Options::from_args(ruby, args, "emulation")?
            .map(Builder::from_options)
            .transpose()?
            .unwrap_or_default();

        let emulation = wreq_util::Emulation::builder()
            .profile(
                params
                    .profile
                    .take()
                    .map(|obj| obj.into_ffi())
                    .unwrap_or_default(),
            )
            .platform(
                params
                    .platform
                    .take()
                    .map(|os| os.into_ffi())
                    .unwrap_or_default(),
            )
            .http2(params.http2.unwrap_or(true))
            .headers(params.headers.unwrap_or(true))
            .build()
            .into_emulation();

        Ok(Self(emulation))
    }
}

pub fn include(ruby: &Ruby, gem_module: &RModule) -> Result<(), Error> {
    // Profile enum binding
    let profile = crate::define_wrapped_class::<Profile>(ruby, gem_module, "Profile")?;
    profile.define_method("to_s", method!(Profile::to_s, 0))?;
    profile.define_method("==", method!(Profile::equals, 1))?;
    profile.define_method("eql?", method!(Profile::is_eql, 1))?;
    profile.define_method("hash", method!(Profile::hash_value, 0))?;
    Profile::define_constants(profile)?;

    // Platform enum binding
    let platform = crate::define_wrapped_class::<Platform>(ruby, gem_module, "Platform")?;
    platform.define_method("to_s", method!(Platform::to_s, 0))?;
    platform.define_method("to_sym", method!(Platform::to_sym, 0))?;
    platform.define_method("==", method!(Platform::equals, 1))?;
    platform.define_method("eql?", method!(Platform::is_eql, 1))?;
    platform.define_method("hash", method!(Platform::hash_value, 0))?;
    Platform::define_constants(platform)?;

    // Emulation class binding
    let emulation = crate::define_wrapped_class::<Emulation>(ruby, gem_module, "Emulation")?;
    emulation.define_singleton_method("new", function!(Emulation::new, -1))?;
    Ok(())
}
