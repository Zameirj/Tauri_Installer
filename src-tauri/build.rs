fn main() {
  // Built apps ask for administrator rights once, at start-up, so the product installers it starts
  // run elevated without a UAC prompt each. Dev builds (`tauri dev`, `cargo test`) keep the default
  // manifest: an exe that requires elevation cannot be started from a terminal that is not elevated.
  let mut attributes = tauri_build::Attributes::new();
  if !tauri_build::is_dev() {
    attributes = attributes.windows_attributes(
      tauri_build::WindowsAttributes::new().app_manifest(include_str!("windows-admin.manifest")),
    );
  }
  tauri_build::try_build(attributes).expect("failed to run build script");
}
