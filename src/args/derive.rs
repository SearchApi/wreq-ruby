derive_deftly::define_derive_deftly! {
    /// Derive a single-pass parser for structs of `Option<T>` fields.
    /// `present` retains explicit nil (JSON null), `serde` preserves nested error
    /// paths and `supported` checks platform support. `requires_enabled` checks
    /// a converted flag before `defer` runs native conversions. `consume`
    /// transfers ownership last.
    RubyArgs for struct:

    #[derive(Default)]
    struct $< $tname Raw > {
        $( $fname: Option<magnus::Value>, )
    }

    impl $crate::args::fields::Fields for $< $tname Raw > {
        #[inline]
        fn slot(&mut self, name: &str) -> Option<&mut Option<magnus::Value>> {
            match name {
                $( stringify!($fname) => Some(&mut self.$fname), )
                _ => None,
            }
        }
    }

    impl $< $tname Raw > {
        $(
            #[inline]
            fn $fname(&self) -> $crate::args::fields::Field {
                $crate::args::fields::Field::new(
                    stringify!($fname),
                    ${if fmeta(arg(present)) {
                        self.$fname
                    } else {
                        self.$fname.filter(|v| !magnus::value::ReprValue::is_nil(*v))
                    }},
                )
            }
        )
    }

    ${define PARSED $< parsed_ $fname >}
    ${define REQUIRED_FLAG $< ${fmeta(arg(requires_enabled)) as ident} >}
    ${define CONVERT {
        let $PARSED: $ftype = if let Some((name, value)) = raw.$fname().into_parts() {
            Some(${if fmeta(arg(serde)) {
                ::serde_magnus::options::deserialize_option(ruby, name, value)?
            } else {
                $crate::args::fields::convert(ruby, name, value)?
            }})
        } else {
            None
        };
    }}

    impl $ttype {
        /// Parse a hash that does not need additional validation rules.
        ///
        /// # Errors
        ///
        /// Returns option key, platform or value errors from `parse_ruby_hash`.
        #[allow(dead_code)]
        pub(crate) fn from_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
        ) -> Result<Self, magnus::Error> {
            Self::parse_ruby_hash(ruby, hash, |_| Ok(()), |_| Ok(()))
        }

        /// # Errors
        ///
        /// Check keys and raw conflicts before ordinary values, then validate
        /// option relationships before native conversions can call into Ruby.
        fn parse_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
            before_values: impl FnOnce(&$< $tname Raw >) -> Result<(), magnus::Error>,
            after_values: impl FnOnce(&$< $tname Raw >) -> Result<(), magnus::Error>,
        ) -> Result<Self, magnus::Error> {
            use $crate::args::fields::Fields as _;

            if hash.is_empty() {
                return Ok(Self::default());
            }

            let mut raw = $< $tname Raw >::default();
            raw.scan(ruby, hash)?;
            $(
                ${when fmeta(arg(supported))}
                raw.$fname().check_supported(ruby, ${fmeta(arg(supported)) as path})?;
            )
            before_values(&raw)?;

            // Validate locals so only the application step reads the finished builder's fields.
            ${for fields { ${when not(any(fmeta(arg(defer)), fmeta(arg(consume))))} $CONVERT }}
            after_values(&raw)?;
            $(
                ${when fmeta(arg(requires_enabled))}
                if $PARSED.is_some() && $< parsed_ $REQUIRED_FLAG > != Some(true) {
                    return Err($crate::error::argument_error(
                        ruby,
                        format!(
                            "option :{} requires :{} to be true",
                            stringify!($fname), stringify!($REQUIRED_FLAG),
                        ),
                    ));
                }
            )
            ${for fields { ${when fmeta(arg(defer))} $CONVERT }}
            ${for fields { ${when fmeta(arg(consume))} $CONVERT }}
            Ok(Self { $( $fname: $PARSED, ) })
        }
    }
}

#[allow(clippy::single_component_path_imports)]
pub(crate) use derive_deftly_template_RubyArgs;
