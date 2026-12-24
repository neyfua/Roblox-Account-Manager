#[cfg(target_os = "windows")]
#[tauri::command]
async fn launch_roblox(
    app: tauri::AppHandle,
    state: tauri::State<'_, AccountStore>,
    settings: tauri::State<'_, SettingsStore>,
    versions: tauri::State<'_, data::versions::VersionsCatalogStore>,
    user_id: i64,
    place_id: i64,
    job_id: String,
    launch_data: String,
    follow_user: bool,
    join_vip: bool,
    link_code: String,
    shuffle_job: bool,
) -> Result<(), String> {
    use platform::windows;

    let is_teleport = settings.get_bool("Developer", "IsTeleport");
    let configured_old_join = settings.get_bool("Developer", "UseOldJoin");
    let auto_close_last_process = settings.get_bool("General", "AutoCloseLastProcess");
    let auto_close_multi_conflicts = settings.get_bool("General", "AutoCloseRobloxForMultiRbx");
    let start_minimized = settings.get_bool("General", "StartRobloxMinimized");

    let account_snapshot_for_version = state.get_all()?;
    let account_version_override = account_snapshot_for_version
        .iter()
        .find(|a| a.user_id == user_id)
        .and_then(|a| a.fields.get("RobloxVersion").cloned())
        .filter(|v| !v.trim().is_empty());

    let (mut resolved_base_path, resolved_version_id) = install_path_or_reinstall(
        windows::resolve_roblox_install_path(account_version_override.as_deref(), &settings, &versions),
        isolation_reinstalls_roblox(&settings),
    )?;
    let isolation_will_wipe_install = settings
        .get_string("Isolation", "Mode")
        .eq_ignore_ascii_case("Full")
        && resolved_version_id.is_none();
    let reinstall_roblox = isolation_will_wipe_install && isolation_reinstalls_roblox(&settings);
    let fresh_path = isolate_and_reinstall_roblox(&app, &settings, reinstall_roblox).await?;
    let reinstalled = fresh_path.is_some();
    if let Some(fresh) = fresh_path {
        resolved_base_path = fresh;
    }

    let slow_bootstrap = isolation_will_wipe_install && !reinstalled;
    let use_old_join = if reinstalled {
        true
    } else if isolation_will_wipe_install {
        false
    } else {
        configured_old_join || resolved_version_id.is_some()
    };

    let tracker_check = windows::tracker();
    let _ = tracker_check.cleanup_dead_processes();
    let running_keys = tracker_check.running_version_keys();
    if running_keys.iter().any(|k| k != &resolved_version_id) {
        return Err(
            "A Roblox client is already running on a different version. Close it before launching this account on a different Roblox version. Concurrent multi-version support is planned for a future update.".into(),
        );
    }

    let multi_rbx = settings.get_bool("General", "EnableMultiRbx");
    if multi_rbx {
        ensure_multi_roblox_enabled(auto_close_multi_conflicts).await?;
    } else {
        let _ = windows::disable_multi_roblox();
    }

    patch_client_settings_for_launch(&settings, LaunchClientProfile::Normal, Some(&resolved_base_path));

    let tracker = windows::tracker();
    if auto_close_last_process && tracker.get_pid(user_id).is_some() {
        let closed = tracker.kill_for_user_graceful_async(user_id, 4500).await;
        if !closed {
            return Err("Previous Roblox instance did not close before relaunch".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    let mut resolved_launch = resolve_launch_job(&job_id, join_vip, &link_code);
    if follow_user {
        resolved_launch.join_vip = false;
        resolved_launch.link_code.clear();
    }

    let mut actual_job = resolved_launch.job_id.clone();
    if shuffle_job
        && !follow_user
        && !resolved_launch.join_vip
        && resolved_launch.link_code.is_empty()
        && actual_job.trim().is_empty()
    {
        if let Ok(response) = run_with_session_retry(state.inner(), user_id, |cookie| async move {
            api::roblox::get_servers(place_id, "Public", None, Some(&cookie)).await
        })
        .await
        {
            if !response.data.is_empty() {
                let idx = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as usize)
                    % response.data.len();
                actual_job = response.data[idx].id.clone();
            }
        }
    }

    let ticket = run_with_session_retry(state.inner(), user_id, |cookie| async move {
        api::auth::get_auth_ticket(&cookie).await
    })
    .await?;
    let private_join = run_with_session_retry(state.inner(), user_id, |cookie| {
        let resolved_launch = resolved_launch.clone();
        async move { resolve_private_join(&cookie, place_id, &resolved_launch).await }
    })
    .await?;

    let browser_tracker_id = record_account_launch(&state, user_id)?;
    let slot = LaunchSlot::acquire().await;

    let pid_wait_secs = if slow_bootstrap { 180 } else { 12 };
    let pending_id = tracker.add_pending_launch(
        user_id,
        resolved_version_id.clone(),
        std::time::Duration::from_secs(pid_wait_secs + 30),
    );

    let spawn_result = if use_old_join {
        windows::launch_old_join_from(
            &resolved_base_path,
            &ticket,
            private_join.place_id,
            &actual_job,
            &launch_data,
            follow_user,
            private_join.use_private_join,
            &private_join.access_code,
            &private_join.link_code,
            is_teleport,
        )
    } else {
        let url = windows::build_launch_url(
            &ticket,
            private_join.place_id,
            &actual_job,
            &browser_tracker_id,
            &launch_data,
            follow_user,
            private_join.use_private_join,
            &private_join.access_code,
            &private_join.link_code,
            is_teleport,
        );
        windows::launch_url(&url)
    };
    if let Err(err) = spawn_result {
        tracker.clear_pending_launch(pending_id);
        return Err(err);
    }

    let detected_pid = slot
        .wait_for_new_pid(std::time::Duration::from_secs(pid_wait_secs))
        .await;
    if let Some(pid) = detected_pid {
        tracker.track_with_version(
            user_id,
            pid,
            browser_tracker_id.clone(),
            resolved_version_id.clone(),
        );
    }
    let pids_before = slot.release();
    if detected_pid.is_some() || !slow_bootstrap {
        tracker.clear_pending_launch(pending_id);
    }
    if let Some(pid) = detected_pid {
        if let Some(version_id) = resolved_version_id.as_deref() {
            if let Some((channel, hash)) = version_id.split_once(':') {
                versions.touch_launched(channel, hash);
            }
        }
        apply_windows_post_launch_profile(Some(&app), &settings, LaunchClientProfile::Normal, pid)
            .await;

        let accounts = state.get_all()?;
        if let Some(account) = accounts.iter().find(|a| a.user_id == user_id) {
            let x = account
                .fields
                .get("Window_Position_X")
                .and_then(|v| v.parse::<i32>().ok());
            let y = account
                .fields
                .get("Window_Position_Y")
                .and_then(|v| v.parse::<i32>().ok());
            let w = account
                .fields
                .get("Window_Width")
                .and_then(|v| v.parse::<i32>().ok());
            let h = account
                .fields
                .get("Window_Height")
                .and_then(|v| v.parse::<i32>().ok());

            if let (Some(x), Some(y), Some(w), Some(h)) = (x, y, w, h) {
                let target_pid = pid;
                tokio::spawn(async move {
                    for _ in 0..45 {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        if let Some(hwnd) = windows::find_main_window(target_pid) {
                            windows::restore_window_position(hwnd, x, y, w, h);
                            break;
                        }
                    }
                });
            }
        }

        if start_minimized {
            let baseline = pids_before.clone();
            tokio::spawn(async move {
                minimize_new_roblox_windows(baseline, std::time::Duration::from_secs(14)).await;
            });
        } else if settings.get_bool("WindowArrange", "AutoArrangeOnLaunch") {
            let padding = settings.get_int("WindowArrange", "Padding").unwrap_or(0) as i32;
            let target_pid = pid;
            tokio::spawn(async move {
                for _ in 0..45 {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    if windows::find_main_window(target_pid).is_some() {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        let _ = tauri::async_runtime::spawn_blocking(move || {
                            windows::arrange_roblox_windows_grid(padding)
                        })
                        .await;
                        break;
                    }
                }
            });
        }
    }

    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
async fn launch_roblox(
    _app: tauri::AppHandle,
    state: tauri::State<'_, AccountStore>,
    settings: tauri::State<'_, SettingsStore>,
    user_id: i64,
    place_id: i64,
    job_id: String,
    launch_data: String,
    follow_user: bool,
    join_vip: bool,
    link_code: String,
    shuffle_job: bool,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let _ = (_app, follow_user, join_vip, link_code, shuffle_job);
        let accounts = state.get_all()?;
        let account = accounts
            .iter()
            .find(|a| a.user_id == user_id)
            .ok_or_else(|| format!("Account with ID {user_id} not found"))?;
        let multi_rbx = settings.get_bool("Linux", "EnableExperimentalMultiRbx");
        if !multi_rbx && platform::linux::tracker_all().iter().any(|i| i.user_id != user_id) {
            return Err(
                "Another Sober instance is already running. Enable Experimental Sober Multi-Instance in Settings -> General to use separate profiles."
                    .into(),
            );
        }
        if multi_rbx {
            platform::linux::enable_multi_roblox()?;
        }
        platform::linux::launch(
            user_id,
            &account.security_token,
            place_id,
            &job_id,
            &launch_data,
        )?;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        use platform::macos;

        let is_teleport = settings.get_bool("Developer", "IsTeleport");
        let use_old_join = settings.get_bool("Developer", "UseOldJoin");
        let auto_close_last_process = settings.get_bool("General", "AutoCloseLastProcess");

        let multi_rbx = settings.get_bool("General", "EnableMultiRbx");
        if multi_rbx {
            let enabled = macos::enable_multi_roblox()?;
            if !enabled {
                return Err(
                    "Failed to enable Multi Roblox. Close all Roblox processes and try again."
                        .into(),
                );
            }
        } else {
            let _ = macos::disable_multi_roblox();
        }

        patch_client_settings_for_launch(&settings, LaunchClientProfile::Normal, None);

        let tracker = macos::tracker();
        if auto_close_last_process && tracker.get_pid(user_id).is_some() {
            tracker.kill_for_user(user_id);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }

        let mut resolved_launch = resolve_launch_job(&job_id, join_vip, &link_code);
        if follow_user {
            resolved_launch.join_vip = false;
            resolved_launch.link_code.clear();
        }

        let mut actual_job = resolved_launch.job_id.clone();
        if shuffle_job && !follow_user && actual_job.trim().is_empty() {
            if let Ok(response) =
                run_with_session_retry(state.inner(), user_id, |cookie| async move {
                    api::roblox::get_servers(place_id, "Public", None, Some(&cookie)).await
                })
                .await
            {
                if !response.data.is_empty() {
                    let idx = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos() as usize)
                        % response.data.len();
                    actual_job = response.data[idx].id.clone();
                }
            }
        }

        let ticket = run_with_session_retry(state.inner(), user_id, |cookie| async move {
            api::auth::get_auth_ticket(&cookie).await
        })
        .await?;
        let private_join = run_with_session_retry(state.inner(), user_id, |cookie| {
            let resolved_launch = resolved_launch.clone();
            async move { resolve_private_join(&cookie, place_id, &resolved_launch).await }
        })
        .await?;

        let browser_tracker_id = record_account_launch(&state, user_id)?;
        let slot = LaunchSlot::acquire().await;

        if use_old_join {
            macos::launch_old_join(
                &ticket,
                private_join.place_id,
                &actual_job,
                &launch_data,
                follow_user,
                private_join.use_private_join,
                &private_join.access_code,
                &private_join.link_code,
                is_teleport,
            )?;
        } else {
            let url = macos::build_launch_url(
                &ticket,
                private_join.place_id,
                &actual_job,
                &browser_tracker_id,
                &launch_data,
                follow_user,
                private_join.use_private_join,
                &private_join.access_code,
                &private_join.link_code,
                is_teleport,
            );
            macos::launch_url(&url)?;
        }

        if let Some(pid) = slot
            .wait_for_new_pid(std::time::Duration::from_secs(12))
            .await
        {
            tracker.track(user_id, pid, browser_tracker_id);
        }

        return Ok(());
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        let _ = (state, settings, user_id, place_id, job_id, launch_data, follow_user, join_vip, link_code, shuffle_job);
        Err("Launching is unavailable on this platform".into())
    }
}

#[cfg(target_os = "windows")]
#[tauri::command]
async fn launch_multiple(
    app: tauri::AppHandle,
    state: tauri::State<'_, AccountStore>,
    settings: tauri::State<'_, SettingsStore>,
    versions: tauri::State<'_, data::versions::VersionsCatalogStore>,
    user_ids: Vec<i64>,
    place_id: i64,
    job_id: String,
    launch_data: String,
    shuffle_job: bool,
    follow_user_id: Option<i64>,
) -> Result<LaunchReport, String> {
    use platform::windows;

    let follow_target = follow_user_id.filter(|id| *id > 0);
    let follow_launch = follow_target.is_some() && job_id.trim().is_empty();
    let tracker = windows::tracker();
    tracker.reset_launch_cancelled();
    if user_ids.is_empty() {
        return Ok(LaunchReport::default());
    }
    let shuffle_job = shuffle_job && follow_target.is_none();
    let delay = settings.get_int("General", "AccountJoinDelay").unwrap_or(8) as u64;
    let multi_rbx = settings.get_bool("General", "EnableMultiRbx");
    let delay = if multi_rbx { delay.max(12) } else { delay };
    let async_join = settings.get_bool("General", "AsyncJoin");
    let is_teleport = settings.get_bool("Developer", "IsTeleport");
    let configured_old_join = settings.get_bool("Developer", "UseOldJoin");
    let auto_close_last_process = settings.get_bool("General", "AutoCloseLastProcess");
    let auto_close_multi_conflicts = settings.get_bool("General", "AutoCloseRobloxForMultiRbx");
    let start_minimized = settings.get_bool("General", "StartRobloxMinimized");
    let mut last_launched_pid: Option<u32> = None;
    let mut report = LaunchReport::default();

    let fresh_standard_path =
        isolate_and_reinstall_roblox(&app, &settings, isolation_reinstalls_roblox(&settings)).await?;
    let reinstalled = fresh_standard_path.is_some();

    let accounts = state.get_all()?;

    for (i, &uid) in user_ids.iter().enumerate() {
        if tracker.is_launch_cancelled() {
            report.cancelled = true;
            break;
        }

        let account = accounts.iter().find(|a| a.user_id == uid);
        let (acct_place, acct_job) = match follow_target {
            Some(target_user_id) if follow_launch => (target_user_id, String::new()),
            Some(_) => (place_id, job_id.clone()),
            None => (
                account
                    .and_then(|a| a.fields.get("SavedPlaceId"))
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(place_id),
                account
                    .and_then(|a| a.fields.get("SavedJobId"))
                    .filter(|v| !v.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| job_id.clone()),
            ),
        };
        let acct_version_override = account
            .and_then(|a| a.fields.get("RobloxVersion").cloned())
            .filter(|v| !v.trim().is_empty());

        let (acct_base_path, acct_version_id) = match windows::resolve_roblox_install_path(
            acct_version_override.as_deref(),
            &settings,
            &versions,
        ) {
            Ok(value) => value,
            Err(err) => {
                report.fail(uid, err);
                pause_launch(LAUNCH_RETRY_PAUSE).await;
                continue;
            }
        };
        let acct_isolation_wipes_install = settings
            .get_string("Isolation", "Mode")
            .eq_ignore_ascii_case("Full")
            && acct_version_id.is_none();
        let acct_reinstalled = reinstalled && acct_isolation_wipes_install;
        let acct_slow_bootstrap = acct_isolation_wipes_install && !acct_reinstalled;
        let acct_base_path = if acct_reinstalled {
            fresh_standard_path.clone().unwrap_or(acct_base_path)
        } else {
            acct_base_path
        };
        let acct_use_old_join = if acct_reinstalled {
            true
        } else if acct_isolation_wipes_install {
            false
        } else {
            configured_old_join || acct_version_id.is_some()
        };

        let _ = tracker.cleanup_dead_processes();
        let running_keys = tracker.running_version_keys();
        if running_keys.iter().any(|k| k != &acct_version_id) {
            report.fail(
                uid,
                "A Roblox client is already running on a different version",
            );
            continue;
        }

        let _ = app.emit(
            "launch-progress",
            serde_json::json!({
                "userId": uid,
                "index": i,
                "total": user_ids.len(),
            }),
        );

        let resolved_launch = resolve_launch_job(&acct_job, false, "");

        let mut actual_job = resolved_launch.job_id.clone();
        if shuffle_job && actual_job.trim().is_empty() {
            if let Ok(response) = run_with_session_retry(state.inner(), uid, |cookie| async move {
                api::roblox::get_servers(acct_place, "Public", None, Some(&cookie)).await
            })
            .await
            {
                if !response.data.is_empty() {
                    let idx = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos() as usize)
                        % response.data.len();
                    actual_job = response.data[idx].id.clone();
                }
            }
        }

        if multi_rbx {
            if let Err(err) = ensure_multi_roblox_enabled(auto_close_multi_conflicts).await {
                report.fail_all(&user_ids[i..], &err);
                break;
            }
        } else {
            let _ = windows::disable_multi_roblox();
        }

        patch_client_settings_for_launch(&settings, LaunchClientProfile::Normal, Some(&acct_base_path));

        if auto_close_last_process && tracker.get_pid(uid).is_some() {
            let closed = tracker.kill_for_user_graceful_async(uid, 4500).await;
            if !closed {
                report.fail(uid, "Previous Roblox instance did not close before relaunch");
                pause_launch(LAUNCH_RETRY_PAUSE).await;
                continue;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }

        let ticket = match run_with_session_retry(state.inner(), uid, |cookie| async move {
            api::auth::get_auth_ticket(&cookie).await
        })
        .await
        {
            Ok(t) => t,
            Err(err) => {
                report.fail(uid, err);
                pause_launch(LAUNCH_RETRY_PAUSE).await;
                continue;
            }
        };
        let private_join = match run_with_session_retry(state.inner(), uid, |cookie| {
            let resolved_launch = resolved_launch.clone();
            async move { resolve_private_join(&cookie, acct_place, &resolved_launch).await }
        })
        .await
        {
            Ok(value) => value,
            Err(err) => {
                report.fail(uid, err);
                pause_launch(LAUNCH_RETRY_PAUSE).await;
                continue;
            }
        };

        let browser_tracker_id = match record_account_launch(&state, uid) {
            Ok(id) => id,
            Err(err) => {
                report.fail(uid, err);
                continue;
            }
        };
        let slot = LaunchSlot::acquire().await;
        if tracker.is_launch_cancelled() {
            report.cancelled = true;
            break;
        }

        let acct_pid_wait_secs = if acct_slow_bootstrap { 180 } else { 12 };
        let acct_pending_id = tracker.add_pending_launch(
            uid,
            acct_version_id.clone(),
            std::time::Duration::from_secs(acct_pid_wait_secs + 30),
        );

        let launch_result = if acct_use_old_join {
            windows::launch_old_join_from(
                &acct_base_path,
                &ticket,
                private_join.place_id,
                &actual_job,
                &launch_data,
                follow_launch,
                private_join.use_private_join,
                &private_join.access_code,
                &private_join.link_code,
                is_teleport,
            )
        } else {
            let url = windows::build_launch_url(
                &ticket,
                private_join.place_id,
                &actual_job,
                &browser_tracker_id,
                &launch_data,
                follow_launch,
                private_join.use_private_join,
                &private_join.access_code,
                &private_join.link_code,
                is_teleport,
            );
            windows::launch_url(&url)
        };

        if let Err(err) = launch_result {
            drop(slot);
            tracker.clear_pending_launch(acct_pending_id);
            report.fail(uid, err);
            pause_launch(LAUNCH_RETRY_PAUSE).await;
            continue;
        }

        let acct_detected_pid = slot
            .wait_for_new_pid(std::time::Duration::from_secs(acct_pid_wait_secs))
            .await;
        if let Some(pid) = acct_detected_pid {
            tracker.track_with_version(uid, pid, browser_tracker_id, acct_version_id.clone());
            report.launched += 1;
        } else {
            report.fail(uid, "Roblox did not start in time");
        }
        let pids_before = slot.release();
        if acct_detected_pid.is_some() || !acct_slow_bootstrap {
            tracker.clear_pending_launch(acct_pending_id);
        }
        if let Some(pid) = acct_detected_pid {
            last_launched_pid = Some(pid);
            if let Some(version_id) = acct_version_id.as_deref() {
                if let Some((channel, hash)) = version_id.split_once(':') {
                    versions.touch_launched(channel, hash);
                }
            }
            apply_windows_post_launch_profile(
                Some(&app),
                &settings,
                LaunchClientProfile::Normal,
                pid,
            )
            .await;
            if start_minimized {
                let baseline = pids_before.clone();
                tokio::spawn(async move {
                    minimize_new_roblox_windows(baseline, std::time::Duration::from_secs(14)).await;
                });
            }
        }

        if i < user_ids.len() - 1 {
            if async_join {
                wait_for_client_window(acct_detected_pid).await;
            } else {
                pause_launch(std::time::Duration::from_secs(delay)).await;
            }
        }
    }

    if !start_minimized && settings.get_bool("WindowArrange", "AutoArrangeOnLaunch") {
        if let Some(target_pid) = last_launched_pid {
            let padding = settings.get_int("WindowArrange", "Padding").unwrap_or(0) as i32;
            tokio::spawn(async move {
                for _ in 0..45 {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    if windows::find_main_window(target_pid).is_some() {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        let _ = tauri::async_runtime::spawn_blocking(move || {
                            windows::arrange_roblox_windows_grid(padding)
                        })
                        .await;
                        break;
                    }
                }
            });
        }
    }

    let _ = app.emit("launch-complete", &report);
    Ok(report)
}

#[cfg(target_os = "linux")]
static SOBER_LAUNCH_CANCELLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(not(target_os = "windows"))]
#[tauri::command]
async fn launch_multiple(
    app: tauri::AppHandle,
    state: tauri::State<'_, AccountStore>,
    settings: tauri::State<'_, SettingsStore>,
    user_ids: Vec<i64>,
    place_id: i64,
    job_id: String,
    launch_data: String,
    shuffle_job: bool,
    follow_user_id: Option<i64>,
) -> Result<LaunchReport, String> {
    #[cfg(target_os = "macos")]
    {
        use platform::macos;

        let follow_target = follow_user_id.filter(|id| *id > 0);
        let follow_launch = follow_target.is_some() && job_id.trim().is_empty();
        let tracker = macos::tracker();
        tracker.reset_launch_cancelled();
        if user_ids.is_empty() {
            return Ok(LaunchReport::default());
        }
        let shuffle_job = shuffle_job && follow_target.is_none();
        let delay = settings.get_int("General", "AccountJoinDelay").unwrap_or(8) as u64;
        let multi_rbx = settings.get_bool("General", "EnableMultiRbx");
        let delay = if multi_rbx { delay.max(12) } else { delay };
        let async_join = settings.get_bool("General", "AsyncJoin");
        let is_teleport = settings.get_bool("Developer", "IsTeleport");
        let use_old_join = settings.get_bool("Developer", "UseOldJoin");
        let auto_close_last_process = settings.get_bool("General", "AutoCloseLastProcess");

        let accounts = state.get_all()?;
        let mut report = LaunchReport::default();

        for (i, &uid) in user_ids.iter().enumerate() {
            if tracker.is_launch_cancelled() {
                report.cancelled = true;
                break;
            }

            let account = accounts.iter().find(|a| a.user_id == uid);
            let (acct_place, acct_job) = match follow_target {
                Some(target_user_id) if follow_launch => (target_user_id, String::new()),
                Some(_) => (place_id, job_id.clone()),
                None => (
                    account
                        .and_then(|a| a.fields.get("SavedPlaceId"))
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(place_id),
                    account
                        .and_then(|a| a.fields.get("SavedJobId"))
                        .filter(|v| !v.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| job_id.clone()),
                ),
            };

            let _ = app.emit(
                "launch-progress",
                serde_json::json!({
                    "userId": uid,
                    "index": i,
                    "total": user_ids.len(),
                }),
            );

            let resolved_launch = resolve_launch_job(&acct_job, false, "");

            let mut actual_job = resolved_launch.job_id.clone();
            if shuffle_job && actual_job.trim().is_empty() {
                if let Ok(response) =
                    run_with_session_retry(state.inner(), uid, |cookie| async move {
                        api::roblox::get_servers(acct_place, "Public", None, Some(&cookie)).await
                    })
                    .await
                {
                    if !response.data.is_empty() {
                        let idx = (std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos() as usize)
                            % response.data.len();
                        actual_job = response.data[idx].id.clone();
                    }
                }
            }

            if multi_rbx {
                let enabled = macos::enable_multi_roblox().and_then(|enabled| {
                    enabled.then_some(()).ok_or_else(|| {
                        "Failed to enable Multi Roblox. Close all Roblox processes and try again."
                            .to_string()
                    })
                });
                if let Err(err) = enabled {
                    report.fail_all(&user_ids[i..], &err);
                    break;
                }
            } else {
                let _ = macos::disable_multi_roblox();
            }

            patch_client_settings_for_launch(&settings, LaunchClientProfile::Normal, None);

            if auto_close_last_process && tracker.get_pid(uid).is_some() {
                tracker.kill_for_user(uid);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }

            let ticket = match run_with_session_retry(state.inner(), uid, |cookie| async move {
                api::auth::get_auth_ticket(&cookie).await
            })
            .await
            {
                Ok(t) => t,
                Err(err) => {
                    report.fail(uid, err);
                    pause_launch(LAUNCH_RETRY_PAUSE).await;
                    continue;
                }
            };
            let private_join =
                match run_with_session_retry(state.inner(), uid, |cookie| {
                    let resolved_launch = resolved_launch.clone();
                    async move { resolve_private_join(&cookie, acct_place, &resolved_launch).await }
                })
                .await
                {
                Ok(value) => value,
                Err(err) => {
                    report.fail(uid, err);
                    pause_launch(LAUNCH_RETRY_PAUSE).await;
                    continue;
                }
            };

            let browser_tracker_id = match record_account_launch(&state, uid) {
                Ok(id) => id,
                Err(err) => {
                    report.fail(uid, err);
                    continue;
                }
            };
            let slot = LaunchSlot::acquire().await;
            if tracker.is_launch_cancelled() {
                report.cancelled = true;
                break;
            }

            let launch_result = if use_old_join {
                macos::launch_old_join(
                    &ticket,
                    private_join.place_id,
                    &actual_job,
                    &launch_data,
                    follow_launch,
                    private_join.use_private_join,
                    &private_join.access_code,
                    &private_join.link_code,
                    is_teleport,
                )
            } else {
                let url = macos::build_launch_url(
                    &ticket,
                    private_join.place_id,
                    &actual_job,
                    &browser_tracker_id,
                    &launch_data,
                    follow_launch,
                    private_join.use_private_join,
                    &private_join.access_code,
                    &private_join.link_code,
                    is_teleport,
                );
                macos::launch_url(&url)
            };

            if let Err(err) = launch_result {
                drop(slot);
                report.fail(uid, err);
                pause_launch(LAUNCH_RETRY_PAUSE).await;
                continue;
            }

            if let Some(pid) = slot
                .wait_for_new_pid(std::time::Duration::from_secs(12))
                .await
            {
                tracker.track(uid, pid, browser_tracker_id);
                report.launched += 1;
            } else {
                report.fail(uid, "Roblox did not start in time");
            }
            drop(slot);

            if i < user_ids.len() - 1 {
                pause_launch(if async_join {
                    CLIENT_SETTLE_TIME
                } else {
                    std::time::Duration::from_secs(delay)
                })
                .await;
            }
        }

        let _ = app.emit("launch-complete", &report);
        return Ok(report);
    }

    #[cfg(target_os = "linux")]
    {
        use platform::linux;
        use std::sync::atomic::Ordering;

        let follow_target = follow_user_id.filter(|id| *id > 0);
        if user_ids.is_empty() {
            return Ok(LaunchReport::default());
        }

        let multi_rbx = settings.get_bool("Linux", "EnableExperimentalMultiRbx");
        if !multi_rbx
            && (user_ids.len() > 1 || linux::tracker_all().iter().any(|p| p.user_id != user_ids[0]))
        {
            return Err(
                "Enable Experimental Sober Multi-Instance in Settings -> General to use separate profiles.".into(),
            );
        }
        if multi_rbx {
            linux::enable_multi_roblox()?;
        }

        SOBER_LAUNCH_CANCELLED.store(false, Ordering::Relaxed);
        let mut report = LaunchReport::default();
        let delay_ms = settings
            .get_int("General", "AccountJoinDelay")
            .unwrap_or(8)
            .clamp(0, 3600) * 1000;
        let shuffle_job = shuffle_job && follow_target.is_none();
        let total = user_ids.len();

        for (index, uid) in user_ids.iter().enumerate() {
            if SOBER_LAUNCH_CANCELLED.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            let _ = app.emit(
                "launch-progress",
                serde_json::json!({ "userId": uid, "index": index, "total": total }),
            );
            let mut actual_job = job_id.clone();
            if shuffle_job && actual_job.trim().is_empty() {
                if let Ok(response) =
                    run_with_session_retry(state.inner(), *uid, |cookie| async move {
                        api::roblox::get_servers(place_id, "Public", None, Some(&cookie)).await
                    })
                    .await
                {
                    if !response.data.is_empty() {
                        let idx = (std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos() as usize)
                            % response.data.len();
                        actual_job = response.data[idx].id.clone();
                    }
                }
            }
            if SOBER_LAUNCH_CANCELLED.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            let result = get_account(&state, *uid).and_then(|account| {
                linux::launch(*uid, &account.security_token, place_id, &actual_job, &launch_data)
            });
            if let Err(error) = result {
                report.fail(*uid, error);
                continue;
            }
            report.launched += 1;
            let _ = app.emit(
                "launch-account-complete",
                serde_json::json!({ "userId": uid }),
            );
            if index + 1 < total {
                sleep_interruptible(&SOBER_LAUNCH_CANCELLED, delay_ms).await;
            }
        }

        let _ = app.emit("launch-complete", &report);
        return Ok(report);
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        let _ = (
            app,
            state,
            settings,
            user_ids,
            place_id,
            job_id,
            launch_data,
            shuffle_job,
            follow_user_id,
        );
        Err("Launching is unavailable on this platform".into())
    }
}

#[tauri::command]
fn cancel_launch() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        platform::windows::tracker().cancel_launch();
    }
    #[cfg(target_os = "macos")]
    {
        platform::macos::tracker().cancel_launch();
    }
    #[cfg(target_os = "linux")]
    SOBER_LAUNCH_CANCELLED.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn stopping_a_sober_batch_interrupts_the_join_delay() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let delay = sleep_interruptible(&SOBER_LAUNCH_CANCELLED, 60_000);
    tokio::pin!(delay);
    assert!(tokio::time::timeout(Duration::ZERO, &mut delay).await.is_err());
    cancel_launch().unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), delay).await;
    SOBER_LAUNCH_CANCELLED.store(false, Ordering::Relaxed);
    assert!(stopped.is_ok());
}

#[tauri::command]
fn cmd_kill_roblox(user_id: i64) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        return Ok(platform::windows::tracker().kill_for_user(user_id));
    }
    #[cfg(target_os = "macos")]
    {
        return Ok(platform::macos::tracker().kill_for_user(user_id));
    }
    #[cfg(target_os = "linux")]
    {
        return Ok(platform::linux::kill_for_user(user_id));
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        let _ = user_id;
        Err("Not supported on this platform".into())
    }
}

#[tauri::command]
fn focus_roblox_window(user_id: i64) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let tracker = platform::windows::tracker();
        let Some(pid) = tracker.get_pid(user_id) else {
            return Ok(false);
        };
        let Some(hwnd) = platform::windows::find_main_window(pid) else {
            return Ok(false);
        };
        return Ok(platform::windows::focus_window(hwnd));
    }
    #[cfg(target_os = "macos")]
    {
        let _ = user_id;
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    {
        // ponytail: Wayland has no window enumeration API for foreign surfaces.
        // Upgrade path: wlr-foreign-toplevel-management protocol integration.
        let _ = user_id;
        return Ok(false);
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        let _ = user_id;
        Ok(false)
    }
}

#[tauri::command]
fn cmd_kill_all_roblox() -> Result<u32, String> {
    #[cfg(target_os = "windows")]
    {
        let tracker = platform::windows::tracker();
        tracker.mark_all_closing();
        let killed = platform::windows::kill_all_roblox();
        let all = tracker.get_all();
        for p in all {
            tracker.untrack(p.user_id);
        }
        return Ok(killed);
    }
    #[cfg(target_os = "macos")]
    {
        let killed = platform::macos::kill_all_roblox();
        let tracker = platform::macos::tracker();
        let all = tracker.get_all();
        for p in all {
            tracker.untrack(p.user_id);
        }
        return Ok(killed);
    }
    #[cfg(target_os = "linux")]
    {
        return Ok(platform::linux::kill_all());
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        Err("Not supported on this platform".into())
    }
}

#[derive(serde::Serialize)]
struct RunningInstance {
    pid: u32,
    user_id: i64,
    browser_tracker_id: String,
}

#[tauri::command]
fn get_running_instances() -> Result<Vec<RunningInstance>, String> {
    #[cfg(target_os = "windows")]
    {
        return Ok(platform::windows::tracker()
            .get_all()
            .into_iter()
            .map(|p| RunningInstance {
                pid: p.pid,
                user_id: p.user_id,
                browser_tracker_id: p.browser_tracker_id,
            })
            .collect());
    }
    #[cfg(target_os = "macos")]
    {
        return Ok(platform::macos::tracker()
            .get_all()
            .into_iter()
            .map(|p| RunningInstance {
                pid: p.pid,
                user_id: p.user_id,
                browser_tracker_id: p.browser_tracker_id,
            })
            .collect());
    }
    #[cfg(target_os = "linux")]
    {
        return Ok(platform::linux::tracker_all()
            .into_iter()
            .map(|p| RunningInstance {
                pid: p.pid,
                user_id: p.user_id,
                browser_tracker_id: p.browser_tracker_id,
            })
            .collect());
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        Ok(Vec::new())
    }
}

#[tauri::command]
fn cmd_enable_multi_roblox() -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        return platform::windows::enable_multi_roblox();
    }
    #[cfg(target_os = "macos")]
    {
        return platform::macos::enable_multi_roblox();
    }
    #[cfg(target_os = "linux")]
    {
        return platform::linux::enable_multi_roblox();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        Err("Not supported on this platform".into())
    }
}

#[tauri::command]
fn cmd_disable_multi_roblox() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        return platform::windows::disable_multi_roblox();
    }
    #[cfg(target_os = "macos")]
    {
        return platform::macos::disable_multi_roblox();
    }
    #[cfg(target_os = "linux")]
    {
        return platform::linux::disable_multi_roblox();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        Ok(())
    }
}

#[tauri::command]
fn cmd_get_roblox_path() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        return platform::windows::get_roblox_path();
    }
    #[cfg(target_os = "macos")]
    {
        return platform::macos::get_roblox_path();
    }
    #[cfg(target_os = "linux")]
    {
        return platform::linux::get_roblox_path();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        Err("Not supported on this platform".into())
    }
}

#[tauri::command]
fn cmd_apply_fps_unlock(max_fps: u32) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        return platform::windows::apply_fps_unlock(max_fps);
    }
    #[cfg(target_os = "macos")]
    {
        return platform::macos::apply_fps_unlock(max_fps);
    }
    #[cfg(target_os = "linux")]
    {
        return platform::linux::apply_fps_unlock(max_fps);
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(target_os = "linux")))]
    {
        let _ = max_fps;
        Err("Not supported on this platform".into())
    }
}
