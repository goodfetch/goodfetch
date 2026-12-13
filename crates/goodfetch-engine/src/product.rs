//! The running Product (ADRs 0087, 0090 and 0095): which Product the engine
//! runs as, its Product version, the channel it was installed from, and the
//! refusal of what that Product lacks, `not_in_product`, whose `fix` names
//! the install command of the Product that carries the request on that
//! channel, or, behind Goodfetch Cloud's gateway, ADR 0096's wording.

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{NotInProductDetails, ProductVersion};

/// The channel a Product's executable was installed from (ADR 0090).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Channel {
    /// npm.
    Npm,
    /// The Python Package Index.
    Pypi,
    /// crates.io, through `cargo install`, which builds from source.
    CratesIo,
    /// Goodfetch's Homebrew tap.
    Homebrew,
    /// The OCI image.
    Oci,
    /// The `.sh` or `.ps1` installer.
    Installer,
}

impl Channel {
    /// Every channel.
    pub const ALL: [Self; 6] = [
        Self::Npm,
        Self::Pypi,
        Self::CratesIo,
        Self::Homebrew,
        Self::Oci,
        Self::Installer,
    ];

    /// Its name, as `GOODFETCH_CHANNEL` and a release build's stamp write
    /// it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pypi => "pypi",
            Self::CratesIo => "crates-io",
            Self::Homebrew => "homebrew",
            Self::Oci => "oci",
            Self::Installer => "installer",
        }
    }

    /// The channel named `name`, if one is.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|channel| channel.name() == name)
    }

    /// The command that installs `product`'s executable on this channel.
    pub fn install_command(self, product: Product) -> String {
        let name = product.as_str();
        match self {
            Self::Npm => format!("npm install @goodfetch/{name}"),
            Self::Pypi => format!("pip install goodfetch-{name}"),
            Self::CratesIo => {
                format!("cargo install goodfetch-{name} --locked --features executable")
            }
            Self::Homebrew => format!("brew install goodfetch/tap/goodfetch-{name}"),
            Self::Oci => format!("docker pull ghcr.io/goodfetch/{name}"),
            Self::Installer if cfg!(windows) => {
                format!("irm https://goodfetch.dev/install/{name}.ps1 | iex")
            }
            Self::Installer => format!("curl -fsSL https://goodfetch.dev/install/{name}.sh | sh"),
        }
    }
}

/// What the engine runs as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Its Product.
    pub product: Product,
    /// Its Product version.
    pub product_version: ProductVersion,
    /// The channel its executable came from.
    pub channel: Channel,
}

/// Where a request for what the Product lacks came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requested<'a> {
    /// A Client's `hello` that needs the Product.
    Hello,
    /// A call of the operation, setting or value named.
    Name(&'a str),
}

impl Identity {
    /// The message and details of `not_in_product` for a request that
    /// `needs` carries and this engine's Product lacks; `behind_gateway`
    /// when the Connection's `hello` came from Goodfetch Cloud's gateway
    /// (ADR 0096).
    pub fn not_in_product(
        &self,
        requested: Requested<'_>,
        needs: Product,
        behind_gateway: bool,
    ) -> (String, NotInProductDetails) {
        let (engine, version, needed) = (self.product.name(), &self.product_version, needs.name());
        let install = self.channel.install_command(needs);
        let (message, fix) = match (requested, behind_gateway) {
            (Requested::Hello, false) => (
                format!("This Client needs {needed}, and this engine is {engine} {version}."),
                format!(
                    "Connect to a {needed} engine, or run with {needed}, which contains everything {engine} does (`{install}`)."
                ),
            ),
            (Requested::Name(name), false) => (
                format!("`{name}` is part of {needed}, and this engine is {engine} {version}."),
                format!(
                    "Run it with {needed}, which contains everything {engine} does (`{install}`), or connect to a {needed} engine."
                ),
            ),
            (Requested::Hello, true) => (
                format!(
                    "Goodfetch Cloud's gateway asked for {needed} on a run of {engine}'s engine."
                ),
                format!("Only a run started for {needed} carries it; start the run for {needed}."),
            ),
            (Requested::Name(name), true) => (
                format!("`{name}` is part of {needed}, and this run is {engine}'s."),
                format!(
                    "Only a run started for {needed} carries `{name}`; start the run for {needed}."
                ),
            ),
        };
        let details = NotInProductDetails {
            product: self.product,
            product_version: self.product_version.clone(),
            needs,
            requested: match requested {
                Requested::Hello => None,
                Requested::Name(name) => Some(name.to_owned()),
            },
            fix,
            install: (!behind_gateway).then_some(install),
            handover: false,
            recipe: None,
        };
        (message, details)
    }

    /// The message and details of `not_in_product` for a Foxhound-only
    /// operation, Plugin kind or Hook stage requested on the run of a Recipe
    /// whose manifest names a smaller Product `manifest_product` (ADR 0096).
    ///
    /// Names the Recipe and its manifest's Product, and tells the author to
    /// name `needs` in the manifest; adds the install command only on a local
    /// engine whose own Product lacks `needs` (`!behind_gateway &&
    /// !self.product.contains(needs)`).
    pub fn not_in_product_for_recipe(
        &self,
        recipe: &str,
        manifest_product: Product,
        requested: &str,
        needs: Product,
        behind_gateway: bool,
    ) -> (String, NotInProductDetails) {
        let (manifest, needed) = (manifest_product.name(), needs.name());
        let install = (!behind_gateway && !self.product.contains(needs))
            .then(|| self.channel.install_command(needs));
        let fix = match &install {
            Some(cmd) => format!(
                "Name {needed} in `{recipe}`'s manifest (`product = \"{}\"`), and run it with {needed}, which contains everything {manifest} does (`{cmd}`).",
                needs.as_str(),
            ),
            None => format!(
                "Name {needed} in `{recipe}`'s manifest (`product = \"{}\"`).",
                needs.as_str(),
            ),
        };
        let message = format!(
            "`{requested}` is part of {needed}, and the Recipe `{recipe}` names {manifest}."
        );
        let details = NotInProductDetails {
            product: manifest_product,
            product_version: self.product_version.clone(),
            needs,
            requested: Some(requested.to_owned()),
            fix,
            install,
            handover: false,
            recipe: Some(recipe.to_owned()),
        };
        (message, details)
    }

    /// The message and details of `not_in_product` for a Group member that
    /// runs `group_member_product`, another Product than this Daemon
    /// group's: Group members run one Product, never one that contains the
    /// other, since runs move between them (ADR 0095). The `fix` starts that
    /// Daemon with the group's Product.
    pub fn not_in_group_product(
        &self,
        group_member_product: Product,
    ) -> (String, NotInProductDetails) {
        let (group, version, other) = (
            self.product.name(),
            &self.product_version,
            group_member_product.name(),
        );
        let install = self.channel.install_command(self.product);
        let details = NotInProductDetails {
            product: self.product,
            product_version: self.product_version.clone(),
            needs: group_member_product,
            requested: None,
            fix: format!(
                "Start that Daemon with {group}, the group's Product (`{install}`): Group members run one Product."
            ),
            install: Some(install),
            handover: false,
            recipe: None,
        };
        (
            format!(
                "This Group member runs {other}, and this Daemon group runs {group} {version}."
            ),
            details,
        )
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;

    use super::{Channel, Identity};

    fn identity(product: Product) -> Identity {
        Identity {
            product,
            product_version: ProductVersion::parse("0.1.0").expect("valid version"),
            channel: Channel::Npm,
        }
    }

    #[test]
    fn recipe_refusal_on_local_collie_engine_names_manifest_and_install() {
        let (message, details) = identity(Product::Collie).not_in_product_for_recipe(
            "prices",
            Product::Collie,
            "crawl.start",
            Product::Foxhound,
            false,
        );
        assert!(message.contains("crawl.start"));
        assert!(message.contains("prices"));
        assert_eq!(details.product, Product::Collie);
        assert_eq!(details.needs, Product::Foxhound);
        assert_eq!(details.requested.as_deref(), Some("crawl.start"));
        assert_eq!(details.recipe.as_deref(), Some("prices"));
        assert_eq!(
            details.install.as_deref(),
            Some("npm install @goodfetch/foxhound")
        );
        assert_eq!(
            details.fix,
            "Name Foxhound in `prices`'s manifest (`product = \"foxhound\"`), and run it with Foxhound, which contains everything Collie does (`npm install @goodfetch/foxhound`)."
        );
    }

    #[test]
    fn recipe_refusal_behind_gateway_omits_install_on_collie_engine() {
        let (_, details) = identity(Product::Collie).not_in_product_for_recipe(
            "prices",
            Product::Collie,
            "fetch.backend",
            Product::Foxhound,
            true,
        );
        assert_eq!(details.product, Product::Collie);
        assert_eq!(details.needs, Product::Foxhound);
        assert_eq!(details.requested.as_deref(), Some("fetch.backend"));
        assert_eq!(details.recipe.as_deref(), Some("prices"));
        assert_eq!(details.install, None);
        assert_eq!(
            details.fix,
            "Name Foxhound in `prices`'s manifest (`product = \"foxhound\"`)."
        );
    }

    #[test]
    fn recipe_refusal_on_foxhound_engine_omits_install_locally_and_behind_gateway() {
        for behind_gateway in [false, true] {
            let (_, details) = identity(Product::Foxhound).not_in_product_for_recipe(
                "prices",
                Product::Collie,
                "sample_crawled_page",
                Product::Foxhound,
                behind_gateway,
            );
            assert_eq!(details.product, Product::Collie);
            assert_eq!(details.needs, Product::Foxhound);
            assert_eq!(details.requested.as_deref(), Some("sample_crawled_page"));
            assert_eq!(details.recipe.as_deref(), Some("prices"));
            assert_eq!(details.install, None);
            assert_eq!(
                details.fix,
                "Name Foxhound in `prices`'s manifest (`product = \"foxhound\"`)."
            );
        }
    }
}
