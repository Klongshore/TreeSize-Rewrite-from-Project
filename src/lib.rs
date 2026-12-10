//! WhatsEatingMyDrive: lists the files and folders on a drive by size.

/// The app's display name.
pub const APP_NAME: &str = "WhatsEatingMyDrive";

/// The line shown when the app starts.
pub fn banner() -> String {
    format!("{APP_NAME} v{}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_starting_banner_shows_app_name() {
        assert!(banner().starts_with("WhatsEatingMyDrive"));
    }

    #[test]
    fn app_starting_banner_shows_package_version() {
        assert!(banner().ends_with(env!("CARGO_PKG_VERSION")));
    }
}
