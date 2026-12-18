use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use plaid_stl::gcp::google_docs::{
    CopyFileInput, CopyFileOutput, CreateDocFromMarkdownInput, CreateDocFromMarkdownOutput,
    CreateFolderInput, CreateFolderOutput, CreateSheetFromCsvInput, UploadFileInput,
    UploadFileOutput,
};
use pulldown_cmark::{html, Options, Parser};
use reqwest::{multipart, Client, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::apis::{AccessScope, ApiError};
use crate::loader::PlaidModule;

/// Defines configuration for the Google Docs API
#[derive(Deserialize)]
pub struct GoogleDocsConfig {
    /// Google OAuth Client ID
    client_id: String,
    /// Google OAuth Client Secret
    client_secret: String,
    /// Google OAuth refresh token, used to obtain valid OAuth Access Token
    refresh_token: String,
    /// Configured writers - maps a folder ID to a list of rules that are allowed to READ or WRITE files
    rw: HashMap<String, HashSet<String>>,
    /// Configured readers - maps a folder ID to a list of rules that are allowed to READ files
    r: HashMap<String, HashSet<String>>,
}

/// Represents the Google Docs API client
pub struct GoogleDocs {
    /// Inner HTTP client used to make requests to Google APIs
    client: Client,
    /// Inner Config
    config: GoogleDocsConfig,
    /// Cached Google OAuth Access Token (Token, Expiry)
    access_token: Mutex<Option<(String, Instant)>>,
    /// Base URL for Google Drive file metadata requests.
    drive_api_url: Url,
}

// Google OAuth Token URL
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
// Google Drive Multipart Upload URL
const DRIVE_UPLOAD_URL: &str =
    "https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart";

const DRIVE_API_URL: &str = "https://www.googleapis.com/drive/v3/files";
const MAX_ANCESTRY_NODES: usize = 1_000;

#[derive(Deserialize)]
struct DriveFileMetadata {
    #[serde(default)]
    parents: Vec<String>,
}

#[derive(Error, Debug)]
pub enum GoogleDocsError {
    #[error("HTTP error: {0}")]
    Reqwest(#[from] reqwest::Error),
    #[error("Missing field in response: {0}")]
    MissingField(&'static str),
    #[error("OAuth error: {description}")]
    OAuth { description: String },
    #[error("Google API error: {0}")]
    GoogleApi(String),
    #[error("Bad Request")]
    BadRequest,
}

impl GoogleDocs {
    pub fn new(config: GoogleDocsConfig) -> Self {
        let client = Client::new();

        Self {
            client,
            config,
            access_token: Mutex::new(None),
            drive_api_url: Url::parse(&format!("{DRIVE_API_URL}/"))
                .expect("DRIVE_API_URL must be a valid URL"),
        }
    }

    fn permission_roots(&self, access_scope: &AccessScope, module: &str) -> HashSet<&str> {
        let mut roots = HashSet::new();

        if *access_scope == AccessScope::Read {
            roots.extend(
                self.config
                    .r
                    .iter()
                    .filter(|(_, modules)| modules.contains(module))
                    .map(|(resource_id, _)| resource_id.as_str()),
            );
        }

        roots.extend(
            self.config
                .rw
                .iter()
                .filter(|(_, modules)| modules.contains(module))
                .map(|(resource_id, _)| resource_id.as_str()),
        );

        roots
    }

    async fn resource_has_ancestor(
        &self,
        resource_id: &str,
        ancestors: &HashSet<&str>,
    ) -> Result<bool, ApiError> {
        if ancestors.contains(resource_id) {
            return Ok(true);
        }

        let access_token = self
            .refresh_access_token()
            .await
            .map_err(ApiError::GoogleDocsError)?;
        let mut pending = VecDeque::from([resource_id.to_string()]);
        let mut visited = HashSet::new();

        while let Some(current_id) = pending.pop_front() {
            if ancestors.contains(current_id.as_str()) {
                return Ok(true);
            }
            if !visited.insert(current_id.clone()) {
                continue;
            }
            if visited.len() > MAX_ANCESTRY_NODES {
                return Err(ApiError::GoogleDocsError(GoogleDocsError::GoogleApi(
                    format!(
                        "Drive ancestry for resource [{resource_id}] exceeded {MAX_ANCESTRY_NODES} nodes"
                    ),
                )));
            }

            let mut url = self.drive_api_url.clone();
            url.path_segments_mut()
                .map_err(|_| {
                    ApiError::GoogleDocsError(GoogleDocsError::GoogleApi(
                        "Drive API URL cannot be used as a base URL".to_string(),
                    ))
                })?
                .pop_if_empty()
                .push(&current_id);
            url.query_pairs_mut()
                .append_pair("fields", "parents")
                .append_pair("supportsAllDrives", "true");

            let response = self
                .client
                .get(url)
                .bearer_auth(&access_token)
                .send()
                .await
                .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

            if !response.status().is_success() {
                let status = response.status();
                let error_text = response
                    .text()
                    .await
                    .map_err(|err| ApiError::GoogleDocsError(err.into()))?;
                return Err(ApiError::GoogleDocsError(GoogleDocsError::GoogleApi(
                    format!(
                        "Get Drive metadata for resource [{current_id}] failed ({status}): {error_text}"
                    ),
                )));
            }

            let metadata: DriveFileMetadata = response
                .json()
                .await
                .map_err(|err| ApiError::GoogleDocsError(err.into()))?;
            pending.extend(metadata.parents);
        }

        Ok(false)
    }

    /// Checks if a module can perform a given action on a specific resource
    /// Modules inherit configured folder permissions for all descendants.
    async fn check_module_permissions(
        &self,
        access_scope: AccessScope,
        module: Arc<PlaidModule>,
        resource_id: &str,
    ) -> Result<(), ApiError> {
        let module_name = module.to_string();
        let roots = self.permission_roots(&access_scope, &module_name);

        if !roots.is_empty() && self.resource_has_ancestor(resource_id, &roots).await? {
            return Ok(());
        }

        warn!(
            "[{module}] failed [{access_scope:?}] permission check for google drive resource [{resource_id}]"
        );
        Err(ApiError::BadRequest)
    }

    /// Returns a valid Access Token, reusing the cached one if valid, or refreshing it
    async fn refresh_access_token(&self) -> Result<String, GoogleDocsError> {
        let mut lock = self.access_token.lock().await;

        if let Some((token, expiry)) = &*lock {
            if Instant::now() < *expiry {
                return Ok(token.clone());
            }
        }

        let params = [
            ("client_id", self.config.client_id.as_str()),
            ("client_secret", self.config.client_secret.as_str()),
            ("refresh_token", self.config.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ];

        let response = self.client.post(TOKEN_URL).form(&params).send().await?;

        if !response.status().is_success() {
            let error_text = response.text().await?;
            return Err(GoogleDocsError::OAuth {
                description: format!("Token refresh failed: {}", error_text),
            });
        }

        let json: Value = response.json().await?;

        let access_token = json
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or(GoogleDocsError::MissingField("access_token"))?;

        let expires_in = json
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(3600);

        let expiry = Instant::now() + Duration::from_secs(expires_in.saturating_sub(60));
        *lock = Some((access_token.clone(), expiry));

        Ok(access_token)
    }

    /// Creates a new folder in Google Drive
    pub async fn create_folder(
        &self,
        input: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let CreateFolderInput { parent_id, name } =
            serde_json::from_str(input).map_err(|err| ApiError::SerdeError(err.to_string()))?;

        info!("[{module}] create_folder in parent [{parent_id}] name [{name}]");

        self.check_module_permissions(AccessScope::Write, module.clone(), &parent_id)
            .await?;

        let access_token = self
            .refresh_access_token()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err))?;

        let body = json!({
            "name": name,
            "mimeType": "application/vnd.google-apps.folder",
            "parents": [parent_id]
        });

        let response = self
            .client
            .post(DRIVE_API_URL)
            .bearer_auth(access_token)
            .json(&body)
            .send()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        if !response.status().is_success() {
            let error_text = response
                .text()
                .await
                .map_err(|err| ApiError::GoogleDocsError(err.into()))?;
            return Err(ApiError::GoogleDocsError(GoogleDocsError::GoogleApi(
                format!("Create Folder failed: {}", error_text),
            )));
        }

        let json: Value = response
            .json()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        let folder_id = json
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or(GoogleDocsError::MissingField("id"))
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?
            .to_string();

        let output = CreateFolderOutput { folder_id };
        let output =
            serde_json::to_string(&output).map_err(|err| ApiError::SerdeError(err.to_string()))?;

        Ok(output)
    }

    /// Copies an existing file/doc to a new location with a new name
    pub async fn copy_file(
        &self,
        input: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let CopyFileInput {
            file_id,
            parent_id,
            name,
        } = serde_json::from_str(input).map_err(|err| ApiError::SerdeError(err.to_string()))?;

        info!("[{module}] copy_file [{file_id}] to parent [{parent_id}] name [{name}]");

        // check this module has access to [read] file_id and [write] parent_folder
        self.check_module_permissions(AccessScope::Read, module.clone(), &file_id)
            .await?;
        self.check_module_permissions(AccessScope::Write, module.clone(), &parent_id)
            .await?;

        let access_token = self
            .refresh_access_token()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err))?;

        let url = format!("{}/{}/copy?supportsAllDrives=true", DRIVE_API_URL, file_id);

        let body = json!({
            "name": name,
            "parents": [parent_id]
        });

        let response = self
            .client
            .post(&url)
            .bearer_auth(access_token)
            .json(&body)
            .send()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        if !response.status().is_success() {
            let error_text = response
                .text()
                .await
                .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

            return Err(ApiError::GoogleDocsError(GoogleDocsError::GoogleApi(
                format!("Copy File failed: {}", error_text),
            )));
        }

        let json: Value = response
            .json()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        let new_file_id = json
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or(GoogleDocsError::MissingField("id"))
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?
            .to_string();

        let output = CopyFileOutput {
            document_id: new_file_id,
        };
        serde_json::to_string(&output).map_err(|err| ApiError::SerdeError(err.to_string()))
    }

    /// Uploads a file to a Google Drive folder using multi-part upload
    pub async fn upload_file(
        &self,
        input: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let UploadFileInput {
            parent_id,
            name,
            content,
            source_mime,
            target_mime,
        } = serde_json::from_str(input).map_err(|err| ApiError::SerdeError(err.to_string()))?;

        info!("[{module}] upload_file to parent [{parent_id}] name [{name}] source_mime [{source_mime}] target_mime [{target_mime}]");

        self.check_module_permissions(AccessScope::Write, module.clone(), &parent_id)
            .await?;

        let access_token = self
            .refresh_access_token()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err))?;

        let metadata = json!({
            "name": name,
            "mimeType": target_mime,
            "parents": [parent_id]
        });

        let metadata_part = multipart::Part::text(metadata.to_string())
            .mime_str("application/json; charset=UTF-8")
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        let content_part = multipart::Part::text(content)
            .mime_str(&source_mime)
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        let form = multipart::Form::new()
            .part("metadata", metadata_part)
            .part("media", content_part);

        let response = self
            .client
            .post(DRIVE_UPLOAD_URL)
            .bearer_auth(access_token)
            .multipart(form)
            .send()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        if !response.status().is_success() {
            let error_text = response
                .text()
                .await
                .map_err(|err| ApiError::GoogleDocsError(err.into()))?;
            return Err(ApiError::GoogleDocsError(GoogleDocsError::GoogleApi(
                format!("Drive Upload failed: {}", error_text),
            )));
        }

        let json: Value = response
            .json()
            .await
            .map_err(|err| ApiError::GoogleDocsError(err.into()))?;

        let document_id = json
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or(ApiError::GoogleDocsError(GoogleDocsError::MissingField(
                "id",
            )))?;

        let output = UploadFileOutput { document_id };
        serde_json::to_string(&output).map_err(|err| ApiError::SerdeError(err.to_string()))
    }

    /// Create Google Doc from markdown content
    pub async fn create_doc_from_markdown(
        &self,
        input: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let CreateDocFromMarkdownInput {
            parent_id,
            name,
            content,
        } = serde_json::from_str(input).map_err(|err| ApiError::SerdeError(err.to_string()))?;

        // convert markdown to html
        let content = markdown_to_html(&content);

        // upload html, auto convert to google doc
        let upload_input = UploadFileInput {
            parent_id,
            name,
            content,
            source_mime: String::from("text/html"),
            target_mime: String::from("application/vnd.google-apps.document"),
        };
        let upload_input = serde_json::to_string(&upload_input)
            .map_err(|err| ApiError::SerdeError(err.to_string()))?;

        let upload_result = self.upload_file(&upload_input, module).await?;
        let upload_output: UploadFileOutput = serde_json::from_str(&upload_result)
            .map_err(|err| ApiError::SerdeError(err.to_string()))?;

        let output = CreateDocFromMarkdownOutput {
            document_id: upload_output.document_id,
        };
        serde_json::to_string(&output).map_err(|err| ApiError::SerdeError(err.to_string()))
    }

    /// Create Google Sheet from csv content
    pub async fn create_sheet_from_csv(
        &self,
        input: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let CreateSheetFromCsvInput {
            parent_id,
            name,
            content,
        } = serde_json::from_str(input).map_err(|err| ApiError::SerdeError(err.to_string()))?;

        let upload_input = UploadFileInput {
            parent_id,
            name,
            content,
            source_mime: String::from("text/csv"),
            target_mime: String::from("application/vnd.google-apps.spreadsheet"),
        };
        let upload_input = serde_json::to_string(&upload_input)
            .map_err(|err| ApiError::SerdeError(err.to_string()))?;

        let upload_result = self.upload_file(&upload_input, module).await?;
        let upload_output: UploadFileOutput = serde_json::from_str(&upload_result)
            .map_err(|err| ApiError::SerdeError(err.to_string()))?;

        let output = CreateDocFromMarkdownOutput {
            document_id: upload_output.document_id,
        };
        serde_json::to_string(&output).map_err(|err| ApiError::SerdeError(err.to_string()))
    }
}

/// utility function for converting markdown into HTML
fn markdown_to_html(md: &str) -> String {
    // Convert Markdown to HTML
    // We enable tables and footnotes for better compatibility
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);

    let parser = Parser::new_ext(md, options);
    let mut output = String::new();
    html::push_html(&mut output, parser);

    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::CONTENT_TYPE;
    use plaid_stl::gcp::google_docs::CopyFileOutput;
    use serde_json::from_value;
    use serde_json::Value;
    use std::io::BufRead;
    use warp::Filter;
    use wasmer::{
        sys::{Cranelift, EngineBuilder},
        Module, Store,
    };

    use crate::loader::LimitValue;

    // helper function to generate a blank module that does nothing
    fn test_module(name: &str, test_mode: bool) -> Arc<PlaidModule> {
        let store = Store::default();
        // stub wasm module, just enough to pass validation
        // https://docs.rs/wabt/latest/wabt/fn.wat2wasm.html
        let wasm = &[
            0, 97, 115, 109, // \0ASM - magic
            1, 0, 0, 0, //  0x01 - version
        ];
        let compiler_config = Cranelift::default();
        let engine = EngineBuilder::new(compiler_config);
        let m = Module::new(&store, wasm).unwrap();

        Arc::new(PlaidModule {
            name: name.to_string(),
            logtype: "test".to_string(),
            digest: String::new(),
            module: m,
            engine: engine.into(),
            computation_limit: 0,
            page_limit: 0,
            storage_current: Default::default(),
            cache: Default::default(),
            storage_limit: LimitValue::Unlimited,
            accessory_data: Default::default(),
            secrets: Default::default(),
            persistent_response: Default::default(),
            test_mode,
        })
    }

    #[tokio::test]
    async fn permission_checks() {
        let folder_name = String::from("root");
        // permissions
        let r = json!({folder_name.clone(): ["module_a"]});
        let r = from_value::<HashMap<String, HashSet<String>>>(r).unwrap();

        let rw = json!({folder_name.clone(): ["module_b"]});
        let rw = from_value::<HashMap<String, HashSet<String>>>(rw).unwrap();

        let config = GoogleDocsConfig {
            client_id: String::default(),
            client_secret: String::default(),
            refresh_token: String::default(),
            r,
            rw,
        };
        let parent_routes = warp::path!("files" / String).map(|resource_id: String| {
            let parents = match resource_id.as_str() {
                "child" => vec!["nested"],
                "nested" => vec!["root"],
                "outside" => vec!["other"],
                "cycle-a" => vec!["cycle-b"],
                "cycle-b" => vec!["cycle-a"],
                _ => vec![],
            };
            warp::reply::json(&json!({ "parents": parents }))
        });
        let (address, server) = warp::serve(parent_routes).bind_ephemeral(([127, 0, 0, 1], 0));
        tokio::spawn(server);

        let mut client = GoogleDocs::new(config);
        client.drive_api_url = Url::parse(&format!("http://{address}/files/")).unwrap();
        *client.access_token.lock().await = Some((
            "test_access_token".to_string(),
            Instant::now() + Duration::from_secs(60),
        ));

        // modules
        let module_a = test_module("module_a", true); // reader
        let module_b = test_module("module_b", true); // writer
        let module_c = test_module("module_c", true); // no access

        // modules can read folder

        client
            .check_module_permissions(AccessScope::Read, module_a.clone(), &folder_name)
            .await
            .unwrap();

        client
            .check_module_permissions(AccessScope::Read, module_b.clone(), &folder_name)
            .await
            .unwrap();

        client
            .check_module_permissions(AccessScope::Read, module_c.clone(), &folder_name)
            .await
            .expect_err("expect to fail with BadRequest");

        // readers can't write
        client
            .check_module_permissions(AccessScope::Write, module_a.clone(), &folder_name)
            .await
            .expect_err("expect to fail with BadRequest");

        client
            .check_module_permissions(AccessScope::Write, module_b.clone(), &folder_name)
            .await
            .unwrap();

        client
            .check_module_permissions(AccessScope::Write, module_c.clone(), &folder_name)
            .await
            .expect_err("expect to fail with BadRequest");

        // Permissions are inherited by nested children.
        client
            .check_module_permissions(AccessScope::Read, module_a.clone(), "child")
            .await
            .unwrap();

        client
            .check_module_permissions(AccessScope::Read, module_b.clone(), "child")
            .await
            .unwrap();

        client
            .check_module_permissions(AccessScope::Write, module_b.clone(), "child")
            .await
            .unwrap();

        // Read permission does not imply write permission.
        client
            .check_module_permissions(AccessScope::Write, module_a.clone(), "child")
            .await
            .expect_err("expect to fail with BadRequest");

        // Other modules and resources outside an allowed root remain denied.
        client
            .check_module_permissions(AccessScope::Read, module_c.clone(), "child")
            .await
            .expect_err("expect to fail with BadRequest");

        client
            .check_module_permissions(AccessScope::Write, module_b.clone(), "outside")
            .await
            .expect_err("expect to fail with BadRequest");

        // Malformed cyclic ancestry terminates and fails closed.
        client
            .check_module_permissions(AccessScope::Write, module_b.clone(), "cycle-a")
            .await
            .expect_err("expect to fail with BadRequest");
    }

    #[tokio::test]
    // cli util OAuth flow to obtain refresh token for a google account
    async fn get_refresh_token() {
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let redirect_uri = "http://localhost:8080".to_string(); // Must match what you set in console

        // Scopes (use space-separated for multiple)
        let scope =
            "https://www.googleapis.com/auth/documents https://www.googleapis.com/auth/drive";

        // Generate auth URL
        let auth_url = reqwest::Url::parse_with_params(
            "https://accounts.google.com/o/oauth2/v2/auth",
            &[
                ("client_id", client_id.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("scope", scope),
                ("response_type", "code"),
                ("access_type", "offline"),
                ("prompt", "consent"),
            ],
        )
        .unwrap()
        .to_string();

        println!("Open this URL in your browser and authorize:\n{}", auth_url);
        println!("After authorization, copy the 'code' from the redirect URL (e.g., http://localhost:8080/?code=XXXX).");

        // Read code from stdin
        let stdin = std::io::stdin();
        let mut code = String::new();
        stdin.lock().read_line(&mut code).unwrap();
        let code = code.trim().to_string();

        // Exchange code for tokens
        let client = reqwest::Client::new();
        let params = [
            ("code", code),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code".to_string()),
        ];

        let response: Value = client
            .post("https://oauth2.googleapis.com/token")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .form(&params)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        println!("Refresh token: {}", response["refresh_token"]);
    }

    #[tokio::test]
    async fn test_create_folder() {
        let m = test_module("test_module", true);
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let refresh_token = std::env::var("REFRESH_TOKEN").unwrap();
        let parent_id = std::env::var("PARENT_ID").unwrap();

        // permissions: allow test_module to [write] to parent_id
        let rw = json!({parent_id.clone(): ["test_module"]});
        let rw = from_value::<HashMap<String, HashSet<String>>>(rw).unwrap();

        let docs = GoogleDocs::new(GoogleDocsConfig {
            client_id,
            client_secret,
            refresh_token,
            rw,
            r: HashMap::new(),
        });

        let input = CreateFolderInput {
            parent_id,
            name: String::from("test_folder"),
        };
        let input = serde_json::to_string(&input).unwrap();

        let output = docs.create_folder(&input, m).await.unwrap();
        let output = serde_json::from_str::<CreateFolderOutput>(&output).unwrap();

        println!("Created {}", output.folder_id);
    }

    #[tokio::test]
    async fn test_copy_file() {
        let m = test_module("test_module", true);
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let refresh_token = std::env::var("REFRESH_TOKEN").unwrap();
        let parent_id = std::env::var("PARENT_ID").unwrap();
        let file_id = std::env::var("FILE_ID").unwrap();

        // permissions: allow test_module to [read] file_id and [write] parent_id
        let rw = json!({parent_id.clone(): ["test_module"]});
        let r = json!({file_id.clone(): ["test_module"]});
        let rw = from_value::<HashMap<String, HashSet<String>>>(rw).unwrap();
        let r = from_value::<HashMap<String, HashSet<String>>>(r).unwrap();

        let docs = GoogleDocs::new(GoogleDocsConfig {
            client_id,
            client_secret,
            refresh_token,
            rw,
            r,
        });

        let input = CopyFileInput {
            parent_id,
            file_id,
            name: String::from("copied file"),
        };
        let input = serde_json::to_string(&input).unwrap();

        let output = docs.copy_file(&input, m).await.unwrap();
        let output = serde_json::from_str::<CopyFileOutput>(&output).unwrap();

        println!(
            "View at: https://docs.google.com/document/d/{}",
            output.document_id
        );
    }

    #[tokio::test]
    async fn create_markdown_doc() {
        let m = test_module("test_module", true);
        // From client-secret.json and the refresh token you obtained
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let refresh_token = std::env::var("REFRESH_TOKEN").unwrap();
        let parent_id = std::env::var("PARENT_ID").unwrap();

        // permissions: allow test module to write to folder_id
        let rw = json!({parent_id.clone(): ["test_module"]});
        let rw = from_value::<HashMap<String, HashSet<String>>>(rw).unwrap();

        let config = GoogleDocsConfig {
            client_id,
            client_secret,
            refresh_token,
            rw,
            r: HashMap::new(),
        };
        let docs = GoogleDocs::new(config);

        let content = r#"
# Document 

Markdown test

"#;

        let input = CreateDocFromMarkdownInput {
            parent_id,
            name: "markdown test".to_string(),
            content: content.to_string(),
        };
        let input = serde_json::to_string(&input).unwrap();

        let output = docs.create_doc_from_markdown(&input, m).await.unwrap();
        let output = serde_json::from_str::<Value>(&output).unwrap();
        let document_id = output["document_id"].as_str().unwrap();

        println!(
            "View at: https://docs.google.com/document/d/{}",
            document_id
        );
    }

    #[tokio::test]
    async fn create_csv_sheet() {
        let m = test_module("test_module", true);
        // From client-secret.json and the refresh token you obtained
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let refresh_token = std::env::var("REFRESH_TOKEN").unwrap();
        let parent_id = std::env::var("PARENT_ID").unwrap();

        // permissions: allow test module to [write] to parent_id
        let rw = json!({parent_id.clone(): ["test_module"]});
        let rw = from_value::<HashMap<String, HashSet<String>>>(rw).unwrap();

        let config = GoogleDocsConfig {
            client_id,
            client_secret,
            refresh_token,
            rw,
            r: HashMap::new(),
        };
        let docs = GoogleDocs::new(config);

        // CSV content
        let content = r#"Item,Cost,Category
Server,5,Hardware"#;

        let input = CreateSheetFromCsvInput {
            parent_id,
            name: "csv test".to_string(),
            content: content.to_string(),
        };
        let input = serde_json::to_string(&input).unwrap();

        let output = docs.create_sheet_from_csv(&input, m).await.unwrap();
        let output = serde_json::from_str::<Value>(&output).unwrap();
        let document_id = output["document_id"].as_str().unwrap();

        println!(
            "Sheet created: https://docs.google.com/spreadsheets/d/{}",
            document_id
        );
    }
}
