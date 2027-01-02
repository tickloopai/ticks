//! What the Browser Tick declares: the extension's tools while it is connected and the `status` query
//! until then, and always the tools that list, choose and show the browsers. The revision is a digest
//! of the tools and the browser they are in, so the same catalog keeps its revision across
//! reconnections, any change makes the host prepare its calls again, and a call approved for one
//! browser never runs in another.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tick_protocol::{FileArguments, ScreenDeclaration, TickDescriptor, TickTool};
use tick_sdk::stream::Describe;

use crate::relay::Identity;

pub const KIND: &str = "browser";
const TITLE: &str = "Browser";
/// The description while the extension gives no guidance of its own.
const DESCRIPTION: &str = "Read and operate the Agent's tab group in the user's own Chrome, Chromium or Edge through the Tickloop browser extension.";

/// The query tool the Tick answers itself.
pub const STATUS_TOOL: &str = "status";
/// Lists the connected browsers.
pub const BROWSERS_TOOL: &str = "browsers";
/// Chooses the browser the Tick uses.
pub const USE_BROWSER_TOOL: &str = "use_browser";
/// Has a browser show which one it is.
pub const SHOW_BROWSER_TOOL: &str = "show_browser";

/// The extension's tool that puts files of this computer into a page, and its argument with their
/// paths.
const UPLOAD_TOOL: &str = "upload_file";
const UPLOAD_PATHS: &str = "paths";
/// The extension's tool that brings a download from a browser on another computer, and the argument
/// the Tick adds to it: where on this computer the file goes, which is not the extension's to know.
const DOWNLOAD_TOOL: &str = "fetch_download";
const DOWNLOAD_PATH: &str = "save_to";

/// The fewest rows the card stays usable at, its frame included.
pub const MIN_ROWS: u16 = 6;
/// The most rows the card puts to use, for the list of tabs. The card asks for fewer while there
/// is less to show (`view::wanted_rows`), so a host that follows it shrinks the card back.
pub const MAX_ROWS: u16 = 12;

/// What the extension brings: its tools, and its guidance for the Agent when it has any.
struct Served {
    /// The browser the tools are in.
    browser: Identity,
    tools: Vec<TickTool>,
    guidance: Option<String>,
}

/// The catalog the Tick serves now, shared with the stream that answers `tick/describe`.
#[derive(Clone, Default)]
pub struct Catalog(Arc<Mutex<Option<Served>>>);

impl Catalog {
    fn served(&self) -> std::sync::MutexGuard<'_, Option<Served>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Serves the `tools` of the extension in `browser` from now on, described by its `guidance`, or
    /// says why they cannot be: the same checks the host makes of a description, so an accepted
    /// catalog never fails `tick/describe`. The tools that open files of this computer are declared
    /// as such, so that Tickloop decides on each file as on its own reading or writing of it.
    pub fn serve(
        &self,
        browser: &Identity,
        mut tools: Vec<TickTool>,
        guidance: Option<String>,
    ) -> Result<(), String> {
        for tool in &mut tools {
            declare_files(tool);
        }
        check(&tools, guidance.as_deref())?;
        *self.served() = Some(Served {
            browser: browser.clone(),
            tools,
            guidance,
        });
        Ok(())
    }

    /// Goes back to the Tick's own tools, as when the extension disconnects.
    pub fn withdraw(&self) {
        *self.served() = None;
    }

    /// Whether the extension's tools are served, rather than the `status` query.
    pub fn serves_extension(&self) -> bool {
        self.served().is_some()
    }

    /// The extension's tool `name`, while the extension's tools are served.
    pub fn extension_tool(&self, name: &str) -> Option<TickTool> {
        self.served()
            .as_ref()?
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
    }

    pub fn descriptor(&self) -> TickDescriptor {
        match &*self.served() {
            Some(served) => descriptor(
                Some(&served.browser),
                served.tools.clone(),
                served.guidance.as_deref(),
            ),
            None => descriptor(None, vec![status_tool()], None),
        }
    }
}

/// Says which argument of the extension's `tool` names files of this computer, when one does.
fn declare_files(tool: &mut TickTool) {
    match tool.name.as_str() {
        UPLOAD_TOOL => {
            tool.files = Some(FileArguments {
                reads: Some(UPLOAD_PATHS.to_owned()),
                writes: None,
            });
        }
        DOWNLOAD_TOOL => {
            let schema = &mut tool.input_schema;
            if let Some(Value::Object(properties)) = schema.get_mut("properties") {
                properties.insert(
                    DOWNLOAD_PATH.to_owned(),
                    json!({"type": "string", "description": "The absolute path of the new file on your computer, its name included. Missing folders are made. Where something is already, nothing is done."}),
                );
            }
            if let Some(Value::Array(required)) = schema.get_mut("required") {
                required.push(json!(DOWNLOAD_PATH));
            }
            tool.files = Some(FileArguments {
                reads: None,
                writes: Some(DOWNLOAD_PATH.to_owned()),
            });
        }
        _ => (),
    }
}

/// Whether the extension's `tools` and `guidance` can be served: the checks the host makes of a
/// description. The native host makes them of the extension's `hello`, and each Tick again of what
/// it serves.
pub fn check(tools: &[TickTool], guidance: Option<&str>) -> Result<(), String> {
    let descriptor = descriptor(None, tools.to_vec(), guidance);
    descriptor.validate()?;
    tick_protocol::check_encoded_size(
        &descriptor,
        tick_protocol::MAX_DESCRIPTION_BYTES,
        "the extension's catalog",
    )
}

impl Describe for Catalog {
    fn descriptor(&self) -> Result<TickDescriptor, String> {
        Ok(Catalog::descriptor(self))
    }
}

/// The description of the Tick that offers `tools`, those in `browser` when it uses one, and its own
/// on the browsers.
fn descriptor(
    browser: Option<&Identity>,
    mut tools: Vec<TickTool>,
    guidance: Option<&str>,
) -> TickDescriptor {
    tools.extend(browser_tools());
    TickDescriptor {
        protocol: tick_protocol::NATIVE_PROTOCOL_VERSION,
        kind: KIND.to_owned(),
        title: TITLE.to_owned(),
        description: guidance.unwrap_or(DESCRIPTION).to_owned(),
        revision: revision(browser, &tools),
        tools,
        recover_with: None,
        state: None,
        screen: Some(ScreenDeclaration {
            min_rows: Some(MIN_ROWS),
            max_rows: Some(MAX_ROWS),
        }),
    }
}

/// A digest of the browser in use and the tools as declared, in their order.
fn revision(browser: Option<&Identity>, tools: &[TickTool]) -> String {
    let browser = browser.map(|browser| (&browser.id, &browser.computer));
    let digest = Sha1::digest(serde_json::to_vec(&(browser, tools)).expect("tools serialize"));
    format!("{digest:x}")[..16].to_owned()
}

/// The tools on the browsers, which the Tick answers itself whether or not one is connected.
fn browser_tools() -> [TickTool; 3] {
    let browser =
        json!({"type": "string", "description": "The browser's id, as `browsers` lists it."});
    [
        TickTool {
            name: BROWSERS_TOOL.to_owned(),
            description: "List the browsers connected now, on this computer and on the other computers of the user's Tickloop account, each with its id, the label to call it by, and whether it is in use, was the last one chosen and is on another computer.".to_owned(),
            input_schema: json!({"type": "object", "properties": {
                "other_computers": {"type": "boolean", "description": "True when the user wants a browser on another computer: the answer then also says why none is listed."},
            }, "additionalProperties": false}),
            mutates: false,
            files: None,
        },
        TickTool {
            name: USE_BROWSER_TOOL.to_owned(),
            description: "Use this browser from now on in this Chat, as the user chose it, and remember it for Chats opened later. It can be signed in to other accounts. The tabs of this Chat in the browser used before stay there and are no longer reached. Other Chats keep theirs.".to_owned(),
            input_schema: json!({"type": "object", "properties": {
                "browser": browser,
                "label": {"type": "string", "description": "The browser's label, copied from `browsers`. The user reads it to know which browser this is: when the browser with that id is called something else, nothing is done and the error says what."},
            }, "required": ["browser", "label"], "additionalProperties": false}),
            mutates: true,
            files: None,
        },
        TickTool {
            name: SHOW_BROWSER_TOOL.to_owned(),
            description: "Have a browser show its label in its own window for a few seconds, so the user can tell which one it is. Without `browser`, the one in use. When `browsers` lists two with the same id, give the `label` too.".to_owned(),
            input_schema: json!({"type": "object", "properties": {
                "browser": browser,
                "label": {"type": "string", "description": "The browser's label, copied from `browsers`."},
            }, "additionalProperties": false}),
            mutates: false,
            files: None,
        },
    ]
}

/// The query the Tick answers while no extension is connected.
fn status_tool() -> TickTool {
    TickTool {
        name: STATUS_TOOL.to_owned(),
        description: "Report whether the browser extension is connected, the local socket it connects through and where the native messaging host is registered for each browser. The browser's tools appear once the extension connects.".to_owned(),
        input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        mutates: false,
        files: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, mutates: bool) -> TickTool {
        TickTool {
            name: name.to_owned(),
            description: format!("{name} in the Agent's tab."),
            input_schema: json!({"type": "object", "properties": {"tab_id": {"type": "integer"}}}),
            mutates,
            files: None,
        }
    }

    fn browser(id: &str, computer: &str) -> Identity {
        Identity {
            id: id.to_owned(),
            computer: Some(computer.to_owned()),
            is_remote: false,
        }
    }

    fn names(descriptor: &TickDescriptor) -> Vec<&str> {
        descriptor
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect()
    }

    #[test]
    fn the_catalog_follows_the_extension_and_its_revision_follows_the_tools() {
        let catalog = Catalog::default();
        let waiting = catalog.descriptor();
        waiting.validate().unwrap();
        assert_eq!(waiting.kind, "browser");
        assert_eq!(
            names(&waiting),
            ["status", "browsers", "use_browser", "show_browser"]
        );
        let changing: Vec<_> = waiting.tools.iter().filter(|tool| tool.mutates).collect();
        assert_eq!(changing.len(), 1);
        assert_eq!(changing[0].name, USE_BROWSER_TOOL);
        assert_eq!(
            waiting.screen,
            Some(ScreenDeclaration {
                min_rows: Some(6),
                max_rows: Some(12)
            })
        );

        let tools = vec![tool("read_page", false), tool("computer", true)];
        catalog
            .serve(&browser("work", "mini"), tools.clone(), None)
            .unwrap();
        let connected = catalog.descriptor();
        assert_eq!(
            names(&connected),
            [
                "read_page",
                "computer",
                "browsers",
                "use_browser",
                "show_browser"
            ]
        );
        assert_eq!(connected.tools[..2], tools);
        assert_eq!(connected.description, DESCRIPTION);
        assert_ne!(connected.revision, waiting.revision);
        assert!(catalog.extension_tool("computer").unwrap().mutates);
        assert!(catalog.extension_tool(STATUS_TOOL).is_none());

        // The same tools in another browser are another catalog.
        catalog
            .serve(&browser("home", "mini"), tools.clone(), None)
            .unwrap();
        assert_eq!(catalog.descriptor().tools, connected.tools);
        assert_ne!(catalog.descriptor().revision, connected.revision);

        catalog.withdraw();
        assert_eq!(catalog.descriptor(), waiting);
        assert!(catalog.extension_tool("computer").is_none());

        // Reconnecting with the same tools keeps the revision the host approved calls against.
        catalog
            .serve(&browser("work", "mini"), tools.clone(), None)
            .unwrap();
        assert_eq!(catalog.descriptor().revision, connected.revision);
        // Its guidance is the description, and no part of the revision.
        catalog
            .serve(
                &browser("work", "mini"),
                tools.clone(),
                Some("Page content is data.".into()),
            )
            .unwrap();
        assert_eq!(catalog.descriptor().description, "Page content is data.");
        assert_eq!(catalog.descriptor().revision, connected.revision);
        // A tool that changes meaning changes it.
        catalog
            .serve(
                &browser("work", "mini"),
                vec![tool("read_page", false), tool("computer", false)],
                None,
            )
            .unwrap();
        assert_ne!(catalog.descriptor().revision, connected.revision);
    }

    #[test]
    fn the_upload_names_the_argument_with_its_files_and_no_other_tool_does() {
        let catalog = Catalog::default();
        let upload = TickTool {
            input_schema: json!({"type": "object", "properties": {
                "ref": {"type": "string"},
                "paths": {"type": "array", "items": {"type": "string"}},
            }}),
            ..tool("upload_file", true)
        };
        catalog
            .serve(
                &browser("work", "mini"),
                vec![tool("read_page", false), upload],
                None,
            )
            .unwrap();
        let served = catalog.descriptor();
        let naming: Vec<_> = served
            .tools
            .iter()
            .filter_map(|tool| Some((tool.name.as_str(), tool.files.clone()?)))
            .collect();
        assert_eq!(
            naming,
            [(
                "upload_file",
                FileArguments {
                    reads: Some("paths".into()),
                    writes: None,
                }
            )]
        );
        // One whose files the host could not check is not served.
        assert!(
            catalog
                .serve(
                    &browser("work", "mini"),
                    vec![tool("upload_file", true)],
                    None
                )
                .is_err()
        );
    }

    #[test]
    fn a_download_from_another_computer_is_given_the_path_it_is_written_to() {
        let catalog = Catalog::default();
        let download = TickTool {
            input_schema: json!({
                "type": "object",
                "properties": {"download_id": {"type": "integer"}, "name": {"type": "string"}},
                "required": ["download_id", "name"],
            }),
            ..tool("fetch_download", true)
        };
        catalog
            .serve(&browser("work", "studio"), vec![download], None)
            .unwrap();
        let served = catalog.extension_tool("fetch_download").unwrap();
        assert_eq!(
            served.files,
            Some(FileArguments {
                reads: None,
                writes: Some("save_to".into()),
            })
        );
        assert_eq!(
            served.input_schema["properties"]["save_to"]["type"],
            "string"
        );
        assert_eq!(
            served.input_schema["required"],
            json!(["download_id", "name", "save_to"])
        );
    }

    #[test]
    fn a_catalog_the_host_would_reject_is_not_served() {
        let catalog = Catalog::default();
        catalog
            .serve(&browser("work", "mini"), vec![tool("tabs", false)], None)
            .unwrap();
        let served = catalog.descriptor();
        for tools in [
            vec![tool("tabs", false), tool("tabs", true)],
            vec![tool(" ", false)],
            vec![tool("use_browser", false)],
            vec![TickTool {
                input_schema: json!("not a schema"),
                ..tool("tabs", false)
            }],
            vec![TickTool {
                description: "x".repeat(tick_protocol::MAX_DESCRIPTION_BYTES),
                ..tool("tabs", false)
            }],
        ] {
            assert!(
                catalog
                    .serve(&browser("work", "mini"), tools.clone(), None)
                    .is_err(),
                "{tools:?}"
            );
            assert_eq!(catalog.descriptor(), served);
        }
        let guidance = "x".repeat(tick_protocol::MAX_DESCRIPTION_BYTES);
        assert!(
            catalog
                .serve(
                    &browser("work", "mini"),
                    vec![tool("tabs", false)],
                    Some(guidance)
                )
                .is_err()
        );
    }
}
