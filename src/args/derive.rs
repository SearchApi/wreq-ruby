derive_deftly::define_derive_deftly! {
    /// Derive a single-pass parser for structs of `Option<T>` fields.
    /// `present` retains explicit nil (JSON null), `serde` preserves nested error
    /// paths, `supported` checks platform support and `defer` delays consumption
    /// until validation succeeds.
    RubyArgs for struct:

    ${if tmeta(apply_fields) {
        // Only the application step reads these fields, so validation cannot mask a missing setter.
        #[deny(dead_code)]
        struct $< $tname Fields > {
            $( $fname: $ftype, )
        }

        impl $ttype {
            #[inline]
            fn into_fields(self) -> $< $tname Fields > {
                $< $tname Fields > { $( $fname: self.$fname, ) }
            }
        }
    }}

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

    ${define CONVERT {
        if let Some((name, value)) = raw.$fname().into_parts() {
            parsed.$fname = Some(${if fmeta(arg(serde)) {
                ::serde_magnus::options::deserialize_option(ruby, name, value)?
            } else {
                $crate::args::fields::convert(ruby, name, value)?
            }});
        }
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
        /// Check keys and conflicts before conversion, and dependencies before
        /// taking ownership of deferred inputs such as a body sender.
        fn parse_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
            validate_raw: impl FnOnce(&$< $tname Raw >) -> Result<(), magnus::Error>,
            validate_parsed: impl FnOnce(&Self) -> Result<(), magnus::Error>,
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
            validate_raw(&raw)?;

            let mut parsed = Self::default();
            ${for fields { ${when not(fmeta(arg(defer)))} $CONVERT }}
            validate_parsed(&parsed)?;
            ${for fields { ${when fmeta(arg(defer))} $CONVERT }}
            Ok(parsed)
        }
    }
}

#[allow(clippy::single_component_path_imports)]
pub(crate) use derive_deftly_template_RubyArgs;
