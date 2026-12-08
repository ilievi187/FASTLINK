use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui;
use fastlink::api_server::{ApiKey, ApiMetrics, ApiServerOptions, ModelBuffer};
use fastlink::llama_rpc::fetch_api_metrics;
use zeroize::Zeroizing;

pub(crate) struct ApiPanel {
    enabled: bool,
    host: String,
    port: String,
    model_id: String,
    context_size: String,
    key: Zeroizing<String>,
    pub(crate) local_auto_offload: bool,
    key_error: Option<String>,
}

impl Default for ApiPanel {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "127.0.0.1".into(),
            port: "8080".into(),
            model_id: "fastlink".into(),
            context_size: "8192".into(),
            key: Zeroizing::default(),
            local_auto_offload: false,
            key_error: None,
        }
    }
}

impl ApiPanel {
    pub(crate) fn draw(&mut self, ui: &mut egui::Ui, active: bool, live: Option<&ApiLive>) {
        ui.add_enabled(
            !active,
            egui::Checkbox::new(&mut self.enabled, "Serve OpenAI-compatible API"),
        );
        if !self.enabled {
            return;
        }
        ui.add_enabled_ui(!active, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Listen host");
                ui.add(egui::TextEdit::singleline(&mut self.host).desired_width(105.0));
                ui.label("Port");
                ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(60.0));
                ui.label("Model ID");
                ui.add(egui::TextEdit::singleline(&mut self.model_id).desired_width(120.0));
                ui.label("Context tokens");
                ui.add(egui::TextEdit::singleline(&mut self.context_size).desired_width(75.0));
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("API key");
                ui.add(
                    egui::TextEdit::singleline(&mut *self.key)
                        .password(true)
                        .desired_width(195.0),
                );
                if ui.button("Generate key").clicked() {
                    match ApiKey::generate() {
                        Ok(key) => {
                            self.key = Zeroizing::new(key);
                            self.key_error = None;
                        }
                        Err(error) => self.key_error = Some(error.to_string()),
                    }
                }
            });
            ui.checkbox(
                &mut self.local_auto_offload,
                "Auto offload on local accelerators",
            );
        });
        if !self.key.is_empty() && ui.button("Copy API key").clicked() {
            ui.ctx().copy_text(self.key.to_string());
        }
        if let Some(error) = &self.key_error {
            ui.label(error);
        }
        if let Some(live) = live {
            live.draw(ui);
        }
    }

    pub(crate) fn options(
        &mut self,
        distributed: bool,
    ) -> Result<Option<ApiServerOptions>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let port = self
            .port
            .trim()
            .parse()
            .map_err(|_| "Use a numeric API port.".to_owned())?;
        if self.key.is_empty() {
            self.key = Zeroizing::new(ApiKey::generate().map_err(|error| error.to_string())?);
        }
        let key = ApiKey::parse(&self.key).map_err(str::to_owned)?;
        let mut api = ApiServerOptions::new(self.host.trim(), port, self.model_id.trim(), key)
            .map_err(str::to_owned)?;
        api.auto_offload = distributed || self.local_auto_offload;
        api.context_size = self
            .context_size
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|size| *size > 0)
            .ok_or_else(|| "Use a positive context size.".to_owned())?;
        Ok(Some(api))
    }

    pub(crate) fn local_offloads(&self) -> bool {
        self.enabled && self.local_auto_offload
    }
}

const CLIENT_PROVIDER_ID: &str = "fastlink-local";
const CLIENT_KEY_ENV: &str = "FASTLINK_API_KEY";

/// Connection metadata only: no API key is retained or serialized.
struct AgentClientSetup<'a> {
    url: String,
    model_id: &'a str,
}

impl<'a> AgentClientSetup<'a> {
    fn new(options: &'a ApiServerOptions) -> Option<Self> {
        options.bind.ip().is_loopback().then(|| Self {
            url: options.base_url(),
            model_id: &options.model_id,
        })
    }

    fn hermes_yaml(&self) -> String {
        // JSON string literals are also YAML double-quoted scalars. Keep IDs
        // such as "null" or "123" as strings in YAML.
        format!(
            "providers:\n  {CLIENT_PROVIDER_ID}:\n    api: {}\n    transport: openai_chat\n    key_env: {CLIENT_KEY_ENV}\n    models:\n      - {}\n",
            serde_json::json!(self.url),
            serde_json::json!(self.model_id),
        )
    }

    fn opencode_json(&self) -> String {
        let config = serde_json::json!({
            "provider": {
                (CLIENT_PROVIDER_ID): {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "FASTLINK",
                    "options": {
                        "baseURL": self.url,
                        "apiKey": format!("{{env:{CLIENT_KEY_ENV}}}"),
                    },
                    "models": { (self.model_id): { "name": self.model_id } },
                },
            },
        });
        format!("{config:#}\n")
    }

    fn draw(&self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Connect agent clients").show(ui, |ui| {
            ui.label(format!(
                "Run the client on this machine. Set {CLIENT_KEY_ENV} in the client’s environment using Copy API key separately."
            ));
            ui.label("Merge the provider entry into the existing client config. The snippets do not contain the key.");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Copy Hermes YAML").clicked() {
                    ui.ctx().copy_text(self.hermes_yaml());
                }
                if ui.button("Copy OpenCode 1.x JSON").clicked() {
                    ui.ctx().copy_text(self.opencode_json());
                }
            });
            ui.label(format!(
                "Choose {CLIENT_PROVIDER_ID} in “hermes model”, or {CLIENT_PROVIDER_ID}/{} in OpenCode.",
                self.model_id,
            ));
        });
    }
}

pub(crate) struct ApiLive {
    pub(crate) options: ApiServerOptions,
    metrics: Option<ApiMetrics>,
    poll: Option<JoinHandle<Option<ApiMetrics>>>,
    next_poll: Instant,
    devices: Vec<ModelBuffer>,
}

impl ApiLive {
    pub(crate) fn new(options: ApiServerOptions, devices: Vec<ModelBuffer>) -> Self {
        Self {
            options,
            metrics: None,
            poll: None,
            next_poll: Instant::now(),
            devices,
        }
    }

    pub(crate) fn refresh(&mut self) {
        if self.poll.as_ref().is_some_and(|poll| poll.is_finished()) {
            self.metrics = self.poll.take().and_then(|poll| poll.join().ok()).flatten();
            self.next_poll = Instant::now() + Duration::from_secs(2);
        }
        if self.poll.is_none() && Instant::now() >= self.next_poll {
            let addr = self.options.bind;
            let key = self.options.key.clone();
            self.poll = thread::Builder::new()
                .name("fastlink-api-metrics".into())
                .spawn(move || fetch_api_metrics(addr, &key).ok())
                .ok();
            self.next_poll = Instant::now() + Duration::from_secs(2);
        }
    }

    fn draw(&self, ui: &mut egui::Ui) {
        let url = self.options.base_url();
        ui.horizontal_wrapped(|ui| {
            ui.add(egui::Label::new(&url).selectable(true));
            if ui.button("Copy API URL").clicked() {
                ui.ctx().copy_text(url);
            }
            ui.label(format!("Model {}", self.options.model_id));
        });
        if let Some(setup) = AgentClientSetup::new(&self.options) {
            setup.draw(ui);
        }
        if let Some(metrics) = &self.metrics {
            let count = |value: Option<u64>| value.map_or("—".into(), |value| value.to_string());
            let rate =
                |value: Option<f64>| value.map_or("—".into(), |value| format!("{value:.2}"));
            ui.label(format!(
                "Active requests {} · Queued {} · Generated tokens {}",
                count(metrics.active_requests),
                count(metrics.queued_requests),
                count(metrics.generated_tokens)
            ));
            ui.label(format!(
                "Server decode {} tokens/sec · Prefill {} tokens/sec",
                rate(metrics.decode_tokens_per_second),
                rate(metrics.prefill_tokens_per_second)
            ));
        } else {
            ui.label("Waiting for server metrics…");
        }
        if !self.devices.is_empty() {
            egui::CollapsingHeader::new("Model memory placement").show(ui, |ui| {
                for device in &self.devices {
                    ui.label(format!("{}  ·  {:.2} MiB", device.device, device.mib));
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "fastlink-private-test-key-do-not-export";

    fn options(host: &str, model: &str) -> ApiServerOptions {
        ApiServerOptions::new(host, 18080, model, ApiKey::parse(KEY).unwrap()).unwrap()
    }

    #[test]
    fn hermes_snippet_only_references_the_key_and_quotes_yaml_scalars() {
        let options = options("::1", "null");
        let setup = AgentClientSetup::new(&options).unwrap();
        let yaml = setup.hermes_yaml();
        assert_eq!(
            yaml,
            "providers:\n  fastlink-local:\n    api: \"http://[::1]:18080/v1\"\n    transport: openai_chat\n    key_env: FASTLINK_API_KEY\n    models:\n      - \"null\"\n",
        );
        assert!(!yaml.contains(KEY));
    }

    #[test]
    fn opencode_v1_snippet_registers_selected_model_without_setting_default() {
        let options = options("127.0.0.1", "fastlink.local-1");
        let setup = AgentClientSetup::new(&options).unwrap();
        let json = setup.opencode_json();
        assert!(!json.contains(KEY));
        let config: serde_json::Value = serde_json::from_str(&json).unwrap();
        let provider = &config["provider"][CLIENT_PROVIDER_ID];
        assert_eq!(provider["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(provider["options"]["baseURL"], "http://127.0.0.1:18080/v1");
        assert_eq!(provider["options"]["apiKey"], "{env:FASTLINK_API_KEY}");
        assert_eq!(
            provider["models"]["fastlink.local-1"]["name"],
            "fastlink.local-1"
        );
        assert!(config.get("model").is_none());
    }

    #[test]
    fn client_snippets_are_not_available_for_non_loopback_options() {
        let mut options = options("127.0.0.1", "fastlink");
        options.bind = "192.0.2.1:18080".parse().unwrap();
        assert!(AgentClientSetup::new(&options).is_none());
    }
}
