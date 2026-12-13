//! Linux panels show a StatusNotifierItem menu and (optionally) a native tooltip.
//! Keep both in sync with the quota and token choices in Settings.
use crate::{provider_display_name, tray_render::TrayRenderPlan};

pub(super) fn summary(plan: &TrayRenderPlan, zh: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for item in &plan.quota_items {
        let metric = match (zh, item.label.as_str()) {
            (true, "Weekly") => "周额度",
            (true, "Session") => "5 小时",
            (true, "Monthly") => "月额度",
            (true, "Quota") => "额度",
            (_, label) => label,
        };
        lines.push(format!(
            "{} · {metric} {}",
            provider_display_name(item.provider),
            item.value
        ));
    }
    if let Some(tokens) = &plan.tokens {
        let today = if zh { "今日" } else { "Today" };
        lines.push(format!("{today} · {} Tokens", tokens.value));
    }
    lines
}

// Watchers can list a well-known service, a unique bus name, or either name
// followed by its object path. Check the owner PID instead of guessing ksni's ID.
#[cfg(target_os = "linux")]
async fn panel_has_our_item(
    watcher: &zbus::Proxy<'_>,
    bus: &zbus::fdo::DBusProxy<'_>,
) -> zbus::Result<bool> {
    if !watcher
        .get_property::<bool>("IsStatusNotifierHostRegistered")
        .await?
    {
        return Ok(false);
    }
    let items: Vec<String> = watcher
        .get_property("RegisteredStatusNotifierItems")
        .await?;
    for item in &items {
        let service = item.split('/').next().unwrap_or_default();
        let Ok(name) = zbus::names::BusName::try_from(service) else {
            continue;
        };
        if bus.get_connection_unix_process_id(name).await.ok() == Some(std::process::id()) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
pub(super) async fn watch_panel(mut changed: impl FnMut(bool)) -> zbus::Result<()> {
    use futures_lite::StreamExt;
    use std::time::Duration;
    use zbus::{fdo::DBusProxy, proxy::CacheProperties, Connection, Proxy};

    const WATCHER: &str = "org.kde.StatusNotifierWatcher";
    const PATH: &str = "/StatusNotifierWatcher";
    let connection = Connection::session().await?;
    let bus = DBusProxy::new(&connection).await?;
    let watcher = zbus::proxy::Builder::<Proxy<'_>>::new(&connection)
        .destination(WATCHER)?
        .interface(WATCHER)?
        .path(PATH)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let properties = Proxy::new(
        &connection,
        WATCHER,
        PATH,
        "org.freedesktop.DBus.Properties",
    )
    .await?;

    // Subscribe before reading. The panel can come and go without changing the
    // watcher owner, and ksni can register after the watcher appears.
    let owners = watcher.receive_owner_changed().await?.map(|_| ());
    let registrations = watcher.receive_all_signals().await?.map(|_| ());
    let property_changes = properties
        .receive_signal_with_args("PropertiesChanged", &[(0, WATCHER)])
        .await?
        .map(|_| ());
    let mut events = owners.or(registrations).or(property_changes);
    loop {
        let available =
            tokio::time::timeout(Duration::from_secs(1), panel_has_our_item(&watcher, &bus)).await;
        changed(matches!(available, Ok(Ok(true))));
        if events.next().await.is_none() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{storage::AppSettings, tray_render};
    use std::collections::BTreeMap;

    #[test]
    fn linux_tray_respects_pinned_providers_metric_and_tokens() {
        let mut settings = AppSettings {
            show_tray_title: true,
            show_tray_tokens: true,
            tray_quota_providers: vec!["codex".into(), "claude".into()],
            hidden_providers: vec!["claude".into()],
            tray_quota_metric: "session".into(),
            ..Default::default()
        };
        let plan = |settings: &AppSettings| {
            tray_render::build_tray_render_plan(
                settings,
                &BTreeMap::new(),
                &BTreeMap::from([("codex".into(), true)]),
                Some("18K".into()),
            )
        };
        assert_eq!(
            summary(&plan(&settings), true),
            ["Codex · 5 小时 …", "今日 · 18K Tokens"]
        );
        assert_eq!(
            summary(&plan(&settings), false),
            ["Codex · Session …", "Today · 18K Tokens"]
        );
        settings.show_tray_title = false;
        assert_eq!(summary(&plan(&settings), false), ["Today · 18K Tokens"]);
        settings.show_tray_tokens = false;
        assert!(summary(&plan(&settings), true).is_empty());
    }
}
