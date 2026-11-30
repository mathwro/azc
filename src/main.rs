mod azure;
mod cache;
mod cli;
mod matcher;
mod model;
mod tui;
mod version;

use std::{
    env,
    error::Error,
    io::{self, IsTerminal, Write},
    process::ExitCode,
    thread,
};

use azure::{AzureCli, AzureError};
use cache::Cache;
use cli::Command;
use matcher::{MatchError, unique_match, unique_tenant_match};
use model::{Subscription, TenantDescription, active_subscription_id, tenants_from_subscriptions};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("azc: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let command = cli::parse(env::args_os().skip(1))?;

    let azure;
    let (selected, previous_active_id, tenant_mode) = match command {
        Command::Help => {
            print!("{}", cli::help());
            return Ok(());
        }
        Command::Version => {
            println!("{}", version::Version);
            return Ok(());
        }
        Command::Current { refresh } => {
            azure = AzureCli::from_env();
            let (subscriptions, descriptions) = load_tenant_query_accounts(&azure, refresh)?;
            println!(
                "{}",
                current_context_message(&subscriptions, &descriptions)?
            );
            return Ok(());
        }
        Command::Previous { refresh } => {
            azure = AzureCli::from_env();
            let previous_id = Cache::for_azure(azure.executable())
                .and_then(|cache| cache.previous_subscription());
            let previous_id = require_previous_subscription_id(previous_id.as_deref())?;
            let subscriptions = azure.list_subscriptions(refresh)?;
            let previous_active = active_subscription_id(&subscriptions).map(str::to_owned);
            let target = resolve_previous_subscription(Some(previous_id), &subscriptions)?.clone();
            (Some(target), previous_active, false)
        }
        Command::Interactive { refresh } => {
            azure = AzureCli::from_env();
            let choice = tui::choose_subscription(azure.clone(), refresh)?;
            resolve_picker_choice(&azure, choice, false)
        }
        Command::Switch { query, refresh } => {
            azure = AzureCli::from_env();
            let subscriptions = azure.list_subscriptions(refresh)?;
            let initial_active = active_subscription_id(&subscriptions).map(str::to_owned);
            match unique_match(&query, &subscriptions) {
                Ok(subscription) => (Some(subscription.clone()), initial_active, false),
                Err(error) => {
                    let choice =
                        recover_in_picker(&azure, error, subscriptions, None, query, false)?;
                    resolve_picker_choice(&azure, choice, false)
                }
            }
        }
        Command::Tenant { query, refresh } => {
            azure = AzureCli::from_env();
            if let Some(query) = query {
                let (subscriptions, descriptions) = load_tenant_query_accounts(&azure, refresh)?;
                let initial_active = active_subscription_id(&subscriptions).map(str::to_owned);
                let tenants = tenants_from_subscriptions(&subscriptions, &descriptions);
                match unique_tenant_match(&query, &tenants) {
                    Ok(tenant) => (
                        Some(subscriptions[tenant.subscription_index].clone()),
                        initial_active,
                        true,
                    ),
                    Err(error) => {
                        let choice = recover_in_picker(
                            &azure,
                            error,
                            subscriptions,
                            Some(descriptions),
                            query,
                            true,
                        )?;
                        resolve_picker_choice(&azure, choice, true)
                    }
                }
            } else {
                let choice = tui::choose_tenant(azure.clone(), refresh)?;
                resolve_picker_choice(&azure, choice, true)
            }
        }
    };

    if let Some(subscription) = selected
        && switch_subscription(&azure, &subscription, confirm_reauthentication)?
    {
        if let Some(cache) = Cache::for_azure(azure.executable()) {
            let previous_id = previous_active_id
                .as_deref()
                .filter(|&prev| prev != subscription.id);
            let _ = cache.record_switch(&subscription.id, previous_id);
        }
        println!("{}", switched_message(&subscription, tenant_mode));
    }
    Ok(())
}

fn load_tenant_query_accounts(
    azure: &AzureCli,
    refresh: bool,
) -> Result<(Vec<Subscription>, Vec<TenantDescription>), AzureError> {
    // `--refresh` rewrites local `azureProfile.json`, which `list_tenants` reads via `az account list --all`.
    if refresh {
        let subscriptions = azure.list_subscriptions(true)?;
        let descriptions = azure.list_tenants().unwrap_or_default();
        return Ok((subscriptions, descriptions));
    }

    thread::scope(|scope| {
        let descriptions = scope.spawn(|| azure.list_tenants());
        let subscriptions = azure.list_subscriptions(false);
        let descriptions = descriptions
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        subscriptions.map(|subscriptions| (subscriptions, descriptions.unwrap_or_default()))
    })
}

fn switched_message(subscription: &Subscription, tenant_mode: bool) -> String {
    if tenant_mode {
        format!(
            "Switched to tenant {} via {} ({})",
            subscription.tenant_id, subscription.name, subscription.id
        )
    } else {
        format!(
            "Switched to {} ({}) in tenant {}",
            subscription.name, subscription.id, subscription.tenant_id
        )
    }
}

fn resolve_picker_choice(
    azure: &AzureCli,
    choice: Option<tui::PickerChoice>,
    tenant_mode: bool,
) -> (Option<Subscription>, Option<String>, bool) {
    let Some(choice) = choice else {
        return (None, None, tenant_mode);
    };
    let previous_active_id = if choice.from_cache {
        azure
            .list_subscriptions(false)
            .ok()
            .and_then(|subs| active_subscription_id(&subs).map(str::to_owned))
            .or(choice.previous_active_id)
    } else {
        choice.previous_active_id
    };
    (Some(choice.selected), previous_active_id, tenant_mode)
}

fn require_previous_subscription_id(previous_id: Option<&str>) -> Result<&str, Box<dyn Error>> {
    previous_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            "no previous subscription recorded yet; switch to another subscription first".into()
        })
}

fn resolve_previous_subscription<'a>(
    previous_id: Option<&str>,
    subscriptions: &'a [Subscription],
) -> Result<&'a Subscription, Box<dyn Error>> {
    let previous_id = require_previous_subscription_id(previous_id)?;
    subscriptions
        .iter()
        .find(|subscription| subscription.id.eq_ignore_ascii_case(previous_id))
        .ok_or_else(|| {
            format!(
                "previous subscription '{previous_id}' is no longer enabled or available in Azure CLI"
            )
            .into()
        })
}

fn current_context_message(
    subscriptions: &[Subscription],
    descriptions: &[TenantDescription],
) -> Result<String, Box<dyn Error>> {
    let Some(current) = active_subscription_id(subscriptions)
        .and_then(|id| subscriptions.iter().find(|sub| sub.id == id))
    else {
        return Err("no active Azure CLI subscription found; run 'az login' or 'azc'".into());
    };
    let tenant_id = current.tenant_id.trim();
    if tenant_id.is_empty() {
        return Ok(format!("{} ({})", current.name, current.id));
    }
    let tenants = tenants_from_subscriptions(subscriptions, descriptions);
    let tenant_display = tenants
        .iter()
        .find(|tenant| tenant.id.eq_ignore_ascii_case(tenant_id))
        .map(model::Tenant::label)
        .filter(|label| !label.eq_ignore_ascii_case(tenant_id))
        .map_or_else(
            || tenant_id.to_owned(),
            |label| format!("{label} ({tenant_id})"),
        );
    Ok(format!(
        "{} ({}) in tenant {}",
        current.name, current.id, tenant_display
    ))
}

fn can_open_picker() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Opens the picker for a direct query without a unique match, or returns the
/// match error when no terminal is available.
fn recover_in_picker(
    azure: &AzureCli,
    error: MatchError,
    subscriptions: Vec<Subscription>,
    descriptions: Option<Vec<TenantDescription>>,
    query: String,
    tenant_mode: bool,
) -> Result<Option<tui::PickerChoice>, Box<dyn Error>> {
    if !can_open_picker() {
        return Err(error.into());
    }
    let shortlist = match error {
        MatchError::NotFound { .. } => None,
        MatchError::Ambiguous { candidates, .. } => {
            Some(candidates.into_iter().map(|(index, _)| index).collect())
        }
    };
    tui::choose_from_query(
        azure.clone(),
        subscriptions,
        descriptions,
        query,
        tenant_mode,
        shortlist,
    )
}

fn switch_subscription(
    azure: &AzureCli,
    subscription: &Subscription,
    confirm: impl FnOnce(&Subscription, &AzureError) -> Result<bool, Box<dyn Error>>,
) -> Result<bool, Box<dyn Error>> {
    match azure.set_subscription(&subscription.id) {
        Ok(()) => return Ok(true),
        Err(error) if error.requires_reauthentication() => {
            if !confirm(subscription, &error)? {
                return Ok(false);
            }
        }
        Err(error) => return Err(error.into()),
    }
    azure.login(&subscription.tenant_id)?;
    azure.set_subscription(&subscription.id)?;
    Ok(true)
}

fn confirm_reauthentication(
    subscription: &Subscription,
    error: &AzureError,
) -> Result<bool, Box<dyn Error>> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        let tenant = if subscription.tenant_id.trim().is_empty() {
            String::new()
        } else {
            format!(" --tenant {}", subscription.tenant_id)
        };
        return Err(format!(
            "{error}\nAzure sign-in may have expired or access may have changed. Run 'az login{tenant}', then retry azc."
        )
        .into());
    }

    eprintln!(
        "azc: Azure could not select {} ({}). Your sign-in may have expired or access may have changed.",
        subscription.name, subscription.id
    );
    if !subscription.tenant_id.trim().is_empty() {
        eprintln!(
            "Sign in to tenant {} and retry this subscription? [y/N]",
            subscription.tenant_id
        );
    } else {
        eprintln!("Sign in to Azure and retry this subscription? [y/N]");
    }
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes"))
}

#[cfg(test)]
mod tests {
    use super::{AzureCli, switched_message};
    use crate::model::Subscription;

    #[test]
    fn formats_subscription_tenant_and_current_messages() {
        let subscription = Subscription {
            id: "sub-id".to_owned(),
            name: "Payments".to_owned(),
            tenant_id: "tenant-a".to_owned(),
            is_default: true,
        };

        assert_eq!(
            switched_message(&subscription, false),
            "Switched to Payments (sub-id) in tenant tenant-a"
        );
        assert_eq!(
            switched_message(&subscription, true),
            "Switched to tenant tenant-a via Payments (sub-id)"
        );
        let descriptions = [crate::model::TenantDescription {
            tenant_id: "tenant-a".to_owned(),
            display_name: "Contoso".to_owned(),
            default_domain: "contoso.example".to_owned(),
        }];
        assert_eq!(
            super::current_context_message(&[subscription.clone()], &descriptions).unwrap(),
            "Payments (sub-id) in tenant Contoso (contoso.example) (tenant-a)"
        );
        assert_eq!(
            super::current_context_message(&[subscription.clone()], &[]).unwrap(),
            "Payments (sub-id) in tenant tenant-a"
        );

        let mut no_tenant = subscription.clone();
        no_tenant.tenant_id = "   ".to_owned();
        assert_eq!(
            super::current_context_message(&[no_tenant], &descriptions).unwrap(),
            "Payments (sub-id)"
        );

        let mut inactive = subscription;
        inactive.is_default = false;
        let err = super::current_context_message(&[inactive], &descriptions).unwrap_err();
        assert!(err.to_string().contains("no active Azure CLI subscription"));
    }

    #[test]
    fn resolves_previous_subscription_and_updates_history_only_on_distinct_switch() {
        let subscriptions = vec![
            Subscription {
                id: "alpha-id".to_owned(),
                name: "Alpha".to_owned(),
                tenant_id: "tenant-a".to_owned(),
                is_default: true,
            },
            Subscription {
                id: "beta-id".to_owned(),
                name: "Beta".to_owned(),
                tenant_id: "tenant-b".to_owned(),
                is_default: false,
            },
        ];
        assert!(super::resolve_previous_subscription(None, &subscriptions).is_err());
        assert!(super::resolve_previous_subscription(Some("missing"), &subscriptions).is_err());
        assert_eq!(
            super::resolve_previous_subscription(Some("BETA-ID"), &subscriptions)
                .unwrap()
                .name,
            "Beta"
        );
        assert!(super::resolve_previous_subscription(Some("   "), &subscriptions).is_err());
        assert_eq!(
            super::active_subscription_id(&subscriptions),
            Some("alpha-id")
        );
        // Cached picker choice queries Azure CLI for live active subscription ID instead of trusting stale cache.
        let fake_choice = crate::tui::PickerChoice {
            selected: subscriptions[1].clone(),
            previous_active_id: Some("stale-cached-id".to_owned()),
            from_cache: false,
        };
        let (_, non_cached_prev, _) =
            super::resolve_picker_choice(&AzureCli::from_env(), Some(fake_choice.clone()), false);
        assert_eq!(non_cached_prev.as_deref(), Some("stale-cached-id"));

        #[cfg(unix)]
        {
            let fake = tenant_query_loading::FakeAzure::new(
                r#"#!/bin/sh
printf '[{"id":"live-active-id","name":"Live","tenantId":"tenant-a","isDefault":true}]\n'
"#,
            );
            let cached_choice = crate::tui::PickerChoice {
                from_cache: true,
                ..fake_choice
            };
            let (_, cached_prev, _) =
                super::resolve_picker_choice(&fake.azure, Some(cached_choice), false);
            assert_eq!(cached_prev.as_deref(), Some("live-active-id"));
        }
    }

    #[cfg(unix)]
    mod tenant_query_loading {
        use super::super::load_tenant_query_accounts;
        use crate::{
            azure::{AzureCli, AzureError},
            model::{Subscription, TenantDescription, tenants_from_subscriptions},
        };
        use std::{
            env, fs,
            hint::black_box,
            os::unix::fs::PermissionsExt,
            path::PathBuf,
            sync::{
                MutexGuard,
                atomic::{AtomicU64, Ordering},
            },
            time::Instant,
        };

        pub(super) struct FakeAzure {
            directory: PathBuf,
            pub(super) azure: AzureCli,
            _guard: MutexGuard<'static, ()>,
        }

        impl FakeAzure {
            pub(super) fn new(script_body: &str) -> Self {
                let guard = crate::azure::tests::SCRIPT_LOCK
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let directory = env::temp_dir().join(format!(
                    "azc-main-tenant-query-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                fs::create_dir(&directory).unwrap();
                let script_path = directory.join("az");
                fs::write(&script_path, script_body).unwrap();
                fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
                Self {
                    directory,
                    azure: AzureCli::with_executable(script_path),
                    _guard: guard,
                }
            }

            fn load(
                &self,
                refresh: bool,
            ) -> Result<(Vec<Subscription>, Vec<TenantDescription>), AzureError> {
                load_tenant_query_accounts(&self.azure, refresh)
            }
        }

        impl Drop for FakeAzure {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.directory);
            }
        }

        #[test]
        fn direct_tenant_query_overlaps_subscription_and_tenant_loading_without_refresh() {
            let fake = FakeAzure::new(
                r#"#!/bin/sh
directory=${0%/*}
case "$*" in
  'account list --output json --only-show-errors')
    attempts=0
    while [ ! -f "$directory/tenants-started" ]; do
      attempts=$((attempts + 1))
      if [ "$attempts" -gt 40 ]; then
        echo 'ERROR: list_subscriptions ran sequentially before list_tenants started' >&2
        exit 3
      fi
      sleep 0.05
    done
    cat <<'EOF'
[{"id":"sub-1","name":"One","tenantId":"tenant-a","isDefault":true},{"id":"sub-2","name":"Two","tenantId":"tenant-b"}]
EOF
    ;;
  'rest --method get --url /tenants?api-version=2022-12-01 --query value[].{tenantId:tenantId,displayName:displayName,defaultDomain:defaultDomain} --output json')
    touch "$directory/tenants-started"
    cat <<'EOF'
[{"tenantId":"tenant-a","displayName":"Contoso","defaultDomain":"contoso.example"}]
EOF
    ;;
  'account list --all --query [].{tenantId:tenantId,displayName:tenantDisplayName,defaultDomain:tenantDefaultDomain} --output json --only-show-errors')
    touch "$directory/tenants-started"
    cat <<'EOF'
[{"tenantId":"tenant-b","displayName":"Fabrikam","defaultDomain":"fabrikam.example"}]
EOF
    ;;
  *) exit 2 ;;
esac
"#,
            );

            let (subscriptions, descriptions) = fake.load(false).unwrap();
            let labels: Vec<String> = tenants_from_subscriptions(&subscriptions, &descriptions)
                .iter()
                .map(|tenant| tenant.label())
                .collect();
            assert_eq!(
                labels,
                ["Contoso (contoso.example)", "Fabrikam (fabrikam.example)"]
            );
        }

        #[test]
        fn direct_tenant_query_propagates_subscription_error_after_joining_tenant_thread() {
            let fake = FakeAzure::new(
                r#"#!/bin/sh
directory=${0%/*}
case "$*" in
  'account list --output json --only-show-errors')
    echo 'ERROR: Please run "az login" to setup account.' >&2
    exit 1
    ;;
  'rest --method get --url /tenants?api-version=2022-12-01 --query value[].{tenantId:tenantId,displayName:displayName,defaultDomain:defaultDomain} --output json')
    sleep 0.1
    touch "$directory/rest-finished"
    echo '[]'
    ;;
  'account list --all --query [].{tenantId:tenantId,displayName:tenantDisplayName,defaultDomain:tenantDefaultDomain} --output json --only-show-errors')
    sleep 0.1
    touch "$directory/all-finished"
    echo '[]'
    ;;
  *) exit 2 ;;
esac
"#,
            );

            let error = fake.load(false).unwrap_err();
            assert!(error.to_string().contains("az login"));
            assert!(fake.directory.join("rest-finished").exists());
            assert!(fake.directory.join("all-finished").exists());
        }

        #[test]
        fn direct_tenant_query_with_refresh_finishes_subscriptions_before_starting_tenants() {
            let fake = FakeAzure::new(
                r#"#!/bin/sh
directory=${0%/*}
case "$*" in
  'account list --output json --only-show-errors --refresh')
    sleep 0.1
    cat <<'EOF' > "$directory/refreshed-metadata.json"
[{"tenantId":"tenant-a","displayName":"Contoso Refreshed","defaultDomain":"contoso.example"},{"tenantId":"tenant-b","displayName":"Fabrikam Refreshed","defaultDomain":"fabrikam.example"}]
EOF
    touch "$directory/refresh-finished"
    cat <<'EOF'
[{"id":"sub-1","name":"One","tenantId":"tenant-a"},{"id":"sub-2","name":"Two","tenantId":"tenant-b","isDefault":true}]
EOF
    ;;
  'rest --method get --url /tenants?api-version=2022-12-01 --query value[].{tenantId:tenantId,displayName:displayName,defaultDomain:defaultDomain} --output json')
    if [ ! -f "$directory/refresh-finished" ]; then
      echo 'ERROR: rest started before --refresh finished' >&2
      exit 3
    fi
    echo '[{"tenantId":"tenant-a","displayName":null,"defaultDomain":null}]'
    ;;
  'account list --all --query [].{tenantId:tenantId,displayName:tenantDisplayName,defaultDomain:tenantDefaultDomain} --output json --only-show-errors')
    if [ ! -f "$directory/refresh-finished" ]; then
      echo 'ERROR: account list --all started before --refresh finished' >&2
      exit 3
    fi
    cat "$directory/refreshed-metadata.json"
    ;;
  *) exit 2 ;;
esac
"#,
            );

            let (subscriptions, descriptions) = fake.load(true).unwrap();
            let labels: Vec<String> = tenants_from_subscriptions(&subscriptions, &descriptions)
                .iter()
                .map(|tenant| tenant.label())
                .collect();
            assert_eq!(
                labels,
                [
                    "Contoso Refreshed (contoso.example)",
                    "Fabrikam Refreshed (fabrikam.example)"
                ]
            );
        }

        #[test]
        #[ignore = "benchmark: cargo test --release --locked -- --ignored --nocapture bench_direct_tenant_query_account_loading"]
        fn bench_direct_tenant_query_account_loading() {
            let fake = FakeAzure::new(
                r#"#!/bin/sh
sleep 0.15
case "$*" in
  'account list --output json --only-show-errors' | 'account list --output json --only-show-errors --refresh')
    cat <<'EOF'
[{"id":"sub-1","name":"One","tenantId":"tenant-a","isDefault":true},{"id":"sub-2","name":"Two","tenantId":"tenant-b"}]
EOF
    ;;
  'rest --method get --url /tenants?api-version=2022-12-01 --query value[].{tenantId:tenantId,displayName:displayName,defaultDomain:defaultDomain} --output json')
    cat <<'EOF'
[{"tenantId":"tenant-a","displayName":"Contoso","defaultDomain":"contoso.example"}]
EOF
    ;;
  'account list --all --query [].{tenantId:tenantId,displayName:tenantDisplayName,defaultDomain:tenantDefaultDomain} --output json --only-show-errors')
    cat <<'EOF'
[{"tenantId":"tenant-b","displayName":"Fabrikam","defaultDomain":"fabrikam.example"}]
EOF
    ;;
  *) exit 2 ;;
esac
"#,
            );
            let azure = &fake.azure;

            // Warmup
            let _ = black_box(load_tenant_query_accounts(black_box(azure), false).unwrap());

            let runs = 5;
            let mut samples_ms = Vec::with_capacity(runs);
            for _ in 0..runs {
                let start = Instant::now();
                let loaded =
                    load_tenant_query_accounts(black_box(azure), black_box(false)).unwrap();
                black_box(loaded);
                samples_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            samples_ms.sort_by(|a, b| a.total_cmp(b));
            let median_ms = samples_ms[runs / 2];
            let mean_ms = samples_ms.iter().sum::<f64>() / runs as f64;
            println!(
                "bench_direct_tenant_query_account_loading (refresh=false, 150ms fake az delay): median={median_ms:.2}ms mean={mean_ms:.2}ms samples={samples_ms:.2?}"
            );
        }
    }
}
