use std::{fs, path::PathBuf};

use magnus::{Error, Ruby};
use wreq::tls::trust::CertStore;

use crate::{error::argument_error, gvl};

pub(super) enum CaBundle {
    Replace(Vec<u8>),
    Additional(Vec<u8>),
}

impl CaBundle {
    /// Load the selected CA option. File reads release the GVL.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` if the selected file cannot be read.
    pub(super) fn from_options(
        ruby: &Ruby,
        ca_file: Option<PathBuf>,
        ca_pem: Option<String>,
        additional_ca_file: Option<PathBuf>,
        additional_ca_pem: Option<String>,
    ) -> Result<Option<Self>, Error> {
        let bundle = if let Some(path) = ca_file {
            CaBundle::Replace(read_ca_file(ruby, path, stringify!(ca_file))?)
        } else if let Some(pem) = ca_pem {
            CaBundle::Replace(pem.into_bytes())
        } else if let Some(path) = additional_ca_file {
            CaBundle::Additional(read_ca_file(ruby, path, stringify!(additional_ca_file))?)
        } else if let Some(pem) = additional_ca_pem {
            CaBundle::Additional(pem.into_bytes())
        } else {
            return Ok(None);
        };
        Ok(Some(bundle))
    }

    /// Build the trust store on the native side of the GVL boundary.
    ///
    /// # Errors
    ///
    /// Returns a native error if loading the certificate paths or PEM bundle fails.
    pub(super) fn into_cert_store(self) -> wreq::Result<CertStore> {
        let builder = CertStore::builder();
        let (builder, pem) = match self {
            Self::Replace(pem) => (builder, pem),
            Self::Additional(pem) => (builder.set_default_paths(), pem),
        };
        builder.add_stack_pem_certs(pem).build()
    }
}

fn read_ca_file(ruby: &Ruby, path: PathBuf, option: &str) -> Result<Vec<u8>, Error> {
    gvl::nogvl(ruby, || fs::read(path))?
        .map_err(|_| argument_error(ruby, format!("{option}: cannot read certificate file")))
}
