mod applog;
mod products;
mod update;

use serde::{Deserialize, Serialize};
use std::time::Duration;
use tauri::webview::PageLoadEvent;
use tauri::Manager;

/// The window is shown anyway after this long if the page never reports it has loaded.
const SHOW_WINDOW_FALLBACK: Duration = Duration::from_secs(5);

const ORG_PRODUCTS_URL: &str =
    "https://api.prod.casewareafrica.com/api/organisations/orgProducts/byDownloadCode/";

/// One product the organisation may download. Only the fields the UI needs are kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgProduct {
    pub product_id: String,
    pub name: String,
    pub version: String,
    /// Raw API value: "cwi", "tmpl", ...
    #[serde(rename = "type", default)]
    pub product_type: String,
    /// Badge text such as "New!", when the product has one.
    #[serde(default)]
    pub notification: Option<String>,
    /// Longer text shown in the info tooltip, when the API sends one.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub licences: Vec<Licence>,
    #[serde(default)]
    pub versions: Vec<ProductVersion>,
}

/// One released version of a product.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProductVersion {
    /// Matches the product's `version`, e.g. "2026.00.003".
    #[serde(default)]
    pub description: String,
}

/// The licence tag and the organisations it belongs to; the rest of the licence object is ignored.
/// Organisations appear on the licence directly or inside its bundles, depending on the product.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Licence {
    #[serde(default)]
    pub tag_name: Option<String>,
    #[serde(default)]
    pub organisations: Vec<Organisation>,
    #[serde(default)]
    pub bundles: Vec<Bundle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bundle {
    #[serde(default)]
    pub organisations: Vec<Organisation>,
}

/// Only the name is kept, for the banner. Codes in the API's organisation object are not passed on.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Organisation {
    #[serde(default)]
    pub name: Option<String>,
}

/// The code is appended to the URL, so only letters, digits and hyphens are allowed.
fn is_safe_download_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[tauri::command]
async fn get_org_products(download_code: String) -> Result<Vec<OrgProduct>, String> {
    let result = fetch_org_products(&download_code).await;
    match &result {
        Ok(products) => applog::write(&format!("Loaded {} product(s) for the download code", products.len())),
        Err(e) => applog::write(&format!("Product list failed: {e}")),
    }
    result
}

/// Internal download code: only employees on the ADAPTIT domain may use it.
const INTERNAL_DOWNLOAD_CODE: &str = "7uulkbzm-zvabbw0h-i0nl26xw-xutma8v0";
const INTERNAL_DOMAIN: &str = "ADAPTIT";

fn internal_code_allowed(code: &str, user_domain: &str) -> bool {
    !code.eq_ignore_ascii_case(INTERNAL_DOWNLOAD_CODE) || user_domain.eq_ignore_ascii_case(INTERNAL_DOMAIN)
}

async fn fetch_org_products(download_code: &str) -> Result<Vec<OrgProduct>, String> {
    let code = download_code.trim();
    let user_domain = std::env::var("USERDOMAIN").unwrap_or_default();
    if !internal_code_allowed(code, &user_domain) {
        return Err("This download code is only available to ADAPTIT employees.".into());
    }
    if !is_safe_download_code(code) {
        return Err("The download code contains characters that are not allowed.".into());
    }

    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?
        .get(format!("{ORG_PRODUCTS_URL}{code}"))
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Could not reach the server: {e}"))?;

    let status = response.status();
    if !status.is_success() {
        return Err(format!("The server answered {status}. Check the download code and try again."));
    }

    response
        .json::<Vec<OrgProduct>>()
        .await
        .map_err(|e| format!("The server sent an unexpected response: {e}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            get_org_products,
            update::check_for_update,
            update::install_update,
            products::download_products,
            products::extract_products,
            products::install_products,
            products::pending_apps
        ])
        // The window starts hidden (tauri.conf.json) and is shown once the page has loaded, so the
        // first thing on screen is the loading screen in index.html, not an empty window while
        // WebView2 starts up.
        .on_page_load(|webview, payload| {
            if payload.event() == PageLoadEvent::Finished {
                let window = webview.window();
                let _ = window.show();
                let _ = window.set_focus();
            }
        })
        .setup(|app| {
            applog::write(&format!("Caseware Installer {} started", app.package_info().version));
            if let Some(window) = app.get_webview_window("main") {
                std::thread::spawn(move || {
                    std::thread::sleep(SHOW_WINDOW_FALLBACK);
                    if !window.is_visible().unwrap_or(true) {
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                });
            }
            let user_domain = std::env::var("USERDOMAIN").unwrap_or_else(|_| "unknown".into());
            applog::write(&format!("User domain: {user_domain}"));
            update::cleanup_old();
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Caseware Installer");
}

#[cfg(test)]
mod tests {
    use super::internal_code_allowed;

    const INTERNAL: &str = "7uulkbzm-zvabbw0h-i0nl26xw-xutma8v0";

    #[test]
    fn internal_code_needs_the_adaptit_domain() {
        assert!(!internal_code_allowed(INTERNAL, "WORKGROUP"));
        assert!(!internal_code_allowed(INTERNAL, ""));
        assert!(internal_code_allowed(INTERNAL, "ADAPTIT"));
        assert!(internal_code_allowed(INTERNAL, "adaptit"));
    }

    #[test]
    fn other_codes_are_not_restricted() {
        assert!(internal_code_allowed("n0edciaz-m68nflzq-fu6kv326-8eo0abd3", "WORKGROUP"));
    }
}
