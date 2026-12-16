use serde::Serialize;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ProviderImageInput {
    LaunchFlag {
        flag: &'static str,
        mechanism: &'static str,
    },
    PromptPath {
        mechanism: &'static str,
    },
    None {
        reason: String,
    },
}
pub fn provider_image_input(provider: &str) -> ProviderImageInput {
    use ProviderImageInput::*;
    match provider {
        "codex" => LaunchFlag {
            flag: "-i",
            mechanism: "codex -i",
        },
        "claude" => PromptPath {
            mechanism: "path in prompt; Claude opens the file",
        },
        "cursor" => None {
            reason: "cursor-agent advertises no image flag and no path attachment".into(),
        },
        "antigravity" => None {
            reason: "agy advertises no image flag and no path attachment".into(),
        },
        _ => None {
            reason: format!("Cyberdeck has no image-input declaration for {provider}"),
        },
    }
}
pub fn provider_accepts_images(provider: &str) -> bool {
    !matches!(
        provider_image_input(provider),
        ProviderImageInput::None { .. }
    )
}
pub fn provider_attaches_images_at_launch(provider: &str) -> bool {
    matches!(
        provider_image_input(provider),
        ProviderImageInput::LaunchFlag { .. }
    )
}
pub fn provider_image_mechanism(provider: &str) -> String {
    match provider_image_input(provider) {
        ProviderImageInput::LaunchFlag { mechanism, .. }
        | ProviderImageInput::PromptPath { mechanism } => mechanism.into(),
        ProviderImageInput::None { reason } => reason,
    }
}
pub fn provider_image_launch_args<'a>(
    provider: &str,
    paths: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let ProviderImageInput::LaunchFlag { flag, .. } = provider_image_input(provider) else {
        return vec![];
    };
    paths
        .into_iter()
        .flat_map(|path| [flag.into(), path.into()])
        .collect()
}
pub fn image_input_refusal(provider: &str, count: usize) -> String {
    let mut title = provider.to_string();
    if let Some(first) = title.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    let subject = if count == 1 {
        "an image".into()
    } else {
        format!("{count} images")
    };
    match provider_image_input(provider) {
        ProviderImageInput::None { reason } => {
            format!("{title} cannot be given {subject}: {reason}")
        }
        ProviderImageInput::LaunchFlag { mechanism, .. }
        | ProviderImageInput::PromptPath { mechanism } => {
            format!("{title} takes {subject} as {mechanism}, not as a launch attachment")
        }
    }
}
