use super::*;

struct Lease {
    state: AppState,
    key: PlayerKey,
    token: Arc<()>,
}

impl Lease {
    fn acquire(state: &AppState, key: PlayerKey) -> Option<Self> {
        let token = Arc::new(());
        let dashmap::mapref::entry::Entry::Vacant(slot) = state.prefetching_guilds.entry(key)
        else {
            return None;
        };
        slot.insert(token.clone());
        Some(Self {
            state: state.clone(),
            key,
            token,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.state
            .prefetching_guilds
            .remove_if(&self.key, |_, owner| Arc::ptr_eq(owner, &self.token));
    }
}

/// Evalúa el estado del reproductor y, si restan 10-15s para el final de la pista actual
/// (o si la cola está vacía tras un salto), pre-resuelve y encola la siguiente pista de la cola.
pub async fn maybe_prefetch_next_track(state: &AppState, key: PlayerKey) {
    // 0. Si el Circuit Breaker está disparado (3 errores continuos), abortar para evitar bucle
    if state.is_circuit_tripped(key) {
        return;
    }

    // 1. Si el modo de repetición es 'track', la pista actual se repite indefinidamente
    if state.get_loop_mode(key) == LoopMode::Track {
        return;
    }

    // 2. Si ya hay una operación de prefetch en curso para este reproductor, evitar llamadas concurrentes
    if state.is_prefetching(key) {
        return;
    }

    // 3. Verificar si hay pistas pendientes en la lista de reproducción o si autoplay está activo
    let has_pending = state
        .pending_playlists
        .get(&key)
        .map(|p| !p.is_empty())
        .unwrap_or(false);

    if !has_pending && !state.is_autoplay(key) {
        return;
    }

    // 4. Obtener el reproductor activo y capturar la época actual para abortar si ocurre un stop concurrente
    let start_epoch = state.current_epoch(key);
    let driver_ref = match state.players.get(&key) {
        Some(d) => d.clone(),
        None => return,
    };

    // 5. Analizar el estado de reproducción y cola de Songbird
    // Minimizar el tiempo de retención del lock de driver: se extrae current_track y q_len
    let (current_track, q_len) = {
        let driver = driver_ref.lock().await;
        (driver.queue().current(), driver.queue().len())
    };

    let (should_prefetch, reason) = if q_len == 0 {
        if has_pending {
            // Cola vacía en Songbird pero hay pistas pendientes en la playlist: arranque de la siguiente
            (
                true,
                "cola vacía, iniciando siguiente pista de playlist pendiente".to_string(),
            )
        } else {
            // Ni hay pistas en Songbird ni pistas pendientes: el reproductor está inactivo o fue detenido con /stop.
            // NO invocar prefetch ni autoplay cuando el reproductor está en reposo.
            (false, String::new())
        }
    } else if q_len == 1 {
        // Solo hay 1 pista en Songbird (la que suena) y 0 pistas siguientes encoladas
        if let Some(ref current) = current_track {
            let meta: Arc<TrackMetadata> = current.data();
            if let Ok(info) = current.get_info().await {
                if info.playing == songbird::tracks::PlayMode::Play {
                    let pos_secs = info.position.as_secs();
                    if let Some(dur_secs) = meta.duration_secs {
                        let remaining = dur_secs.saturating_sub(pos_secs);
                        // Ventana óptima de prefetch: 10 a 15 segundos antes de terminar
                        // (o si la pista completa dura <= 20 segundos)
                        if remaining <= 15 || dur_secs <= 20 {
                            (
                                true,
                                format!(
                                    "pista '{}' próxima a finalizar (restan {}s)",
                                    meta.title, remaining
                                ),
                            )
                        } else {
                            (false, String::new())
                        }
                    } else if pos_secs >= 5 {
                        // Duración desconocida (stream continuo o falta de header):
                        // Aseguramos 1 pista de buffer tras 5s de reproducción estable
                        (
                            true,
                            format!(
                                "pista '{}' con duración no reportada (pos: {}s)",
                                meta.title, pos_secs
                            ),
                        )
                    } else {
                        (false, String::new())
                    }
                } else {
                    (false, String::new())
                }
            } else {
                (false, String::new())
            }
        } else {
            (false, String::new())
        }
    } else {
        // q_len >= 2: Ya existe al menos una pista pre-cargada lista en memoria
        (false, String::new())
    };

    if !should_prefetch {
        return;
    }

    let Some(lease) = Lease::acquire(state, key) else {
        return;
    };
    // 6. Si no hay pistas pendientes pero autoplay está activo, generar recomendaciones vía InnerTube
    // CONDICIÓN ESTRICTA: Solo generar recomendaciones si hay una pista actualmente reproduciéndose
    if !has_pending && state.is_autoplay(key) {
        let seed_opt = if let Some(ref curr) = current_track {
            let meta: Arc<TrackMetadata> = curr.data();
            Some(meta.source_url.clone())
        } else {
            None
        };

        if let Some(seed_url) = seed_opt {
            let clean_id =
                SourceResolver::extract_video_id(&seed_url).unwrap_or_else(|| seed_url.clone());
            info!(guild = key.guild_id, bot = key.bot_id, seed = %clean_id, "Autoplay activo: consultando recomendaciones en InnerTube (radio WEB_REMIX)...");
            if let Ok(items) = state.resolver.related_innertube(&clean_id, 25).await {
                let mut fresh: Vec<_> = items
                    .into_iter()
                    .filter(|item| {
                        if let Some(vid) = SourceResolver::extract_video_id(&item.url) {
                            !state.is_track_seen(key, &vid) && vid != clean_id
                        } else {
                            true
                        }
                    })
                    .collect();

                if fresh.is_empty() {
                    state.clear_seen_tracks(key);
                    fresh = state
                        .resolver
                        .related_innertube(&clean_id, 25)
                        .await
                        .unwrap_or_default();
                }

                let Some(_driver) = lock_current(state, key, &driver_ref, start_epoch).await else {
                    return;
                };
                if !fresh.is_empty() && state.is_autoplay(key) {
                    info!(
                        guild = key.guild_id,
                        bot = key.bot_id,
                        count = fresh.len(),
                        next = %fresh[0].title,
                        "Autoplay: recomendaciones obtenidas y añadidas a la cola pendiente"
                    );
                    let mut list = state.pending_playlists.entry(key).or_default();
                    list.extend(fresh);
                }
            }
        }
    }

    // 7. Activar flag de prefetch y extraer la siguiente pista de pending_playlists
    let Some(driver) = lock_current(state, key, &driver_ref, start_epoch).await else {
        return;
    };
    let next_item = match state.pending_playlists.get_mut(&key) {
        Some(mut list) if !list.is_empty() => list.remove(0),
        _ => {
            return;
        }
    };

    drop(driver);
    let play_opts = state
        .guild_play_options
        .get(&key)
        .map(|o| o.clone())
        .unwrap_or_default();

    let state_clone = state.clone();
    let driver_clone = driver_ref.clone();

    let guard_key = key;
    tokio::spawn(async move {
        let _lease = lease;
        let mut current_item = next_item;
        loop {
            info!(
                guild = guard_key.guild_id,
                bot = guard_key.bot_id,
                next_title = %current_item.title,
                trigger = %reason,
                "Prefetch anticipado: resolviendo y precalentando flujo de audio (gapless)..."
            );

            let resolve_res = state_clone
                .resolver
                .resolve_single(
                    &current_item.url,
                    play_opts.extractor_args.as_deref(),
                    play_opts.extra_args.as_deref(),
                    play_opts.cookies.as_deref(),
                    play_opts.format.as_deref(),
                )
                .await;

            match resolve_res {
                Ok(track) => {
                    let dsp_params = state_clone.get_dsp_params(guard_key);
                    let target_vol = state_clone.get_volume(guard_key);
                    let effective_vol = (target_vol * 0.95).clamp(0.0, 2.0);
                    let track_meta = Arc::new(track.clone());

                    match create_track_with_dsp(
                        state_clone.http_client.clone(),
                        track.stream_url.clone(),
                        track_meta.clone(),
                        dsp_params,
                        play_opts.user_agent.as_deref(),
                    )
                    .await
                    {
                        Ok(songbird_track) => {
                            let handle = {
                                let Some(mut driver) = lock_current(
                                    &state_clone,
                                    guard_key,
                                    &driver_clone,
                                    start_epoch,
                                )
                                .await
                                else {
                                    break;
                                };
                                let h = driver.enqueue(songbird_track).await;
                                let _ = h.set_volume(effective_vol);
                                h
                            };

                            attach_track_events(
                                guard_key,
                                track_meta,
                                &handle,
                                &state_clone.event_tx,
                                Some(state_clone.clone()),
                            );

                            if state_clone.get_loop_mode(guard_key) == LoopMode::Track {
                                let _ = handle.enable_loop();
                            }

                            info!(
                                guild = guard_key.guild_id,
                                bot = guard_key.bot_id,
                                title = %track.title,
                                "Prefetch exitoso: decodificador y stream listos en cola Songbird (transición gapless)"
                            );
                            break;
                        }
                        Err(err) => {
                            warn!(
                                guild = guard_key.guild_id,
                                bot = guard_key.bot_id,
                                title = %track.title,
                                error = %err,
                                "Fallo al abrir stream de pista prefetch; descartando pista fallida"
                            );
                            let Some(driver) =
                                lock_current(&state_clone, guard_key, &driver_clone, start_epoch)
                                    .await
                            else {
                                break;
                            };
                            if driver.queue().is_empty() {
                                if state_clone.record_track_error(guard_key) {
                                    warn!(
                                        guild = guard_key.guild_id,
                                        bot = guard_key.bot_id,
                                        "Circuit Breaker activado durante prefetch/autoplay: deteniendo cola."
                                    );
                                    state_clone.pending_playlists.remove(&guard_key);
                                    let _ = state_clone.event_tx.send(PlayerEvent::TrackError {
                                        guild_id: guard_key.guild_id,
                                        bot_id: Some(guard_key.bot_id),
                                        track: Some(track.to_response()),
                                        error: "Reproducción detenida por protección anti-bucle: múltiples canciones consecutivas no pudieron reproducirse.".to_string(),
                                    });
                                    break;
                                }
                                drop(driver);
                                tokio::time::sleep(Duration::from_millis(500)).await;
                                let Some(_driver) = lock_current(
                                    &state_clone,
                                    guard_key,
                                    &driver_clone,
                                    start_epoch,
                                )
                                .await
                                else {
                                    break;
                                };
                                if let Some(mut list) =
                                    state_clone.pending_playlists.get_mut(&guard_key)
                                    && !list.is_empty()
                                {
                                    current_item = list.remove(0);
                                    continue;
                                }
                            }
                            break;
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        guild = guard_key.guild_id,
                        bot = guard_key.bot_id,
                        url = %current_item.url,
                        title = %current_item.title,
                        error = %err,
                        "Fallo al resolver pista durante prefetch anticipado; continuará con la siguiente de la cola"
                    );
                    let Some(driver) =
                        lock_current(&state_clone, guard_key, &driver_clone, start_epoch).await
                    else {
                        break;
                    };
                    if driver.queue().is_empty() {
                        if state_clone.record_track_error(guard_key) {
                            warn!(
                                guild = guard_key.guild_id,
                                bot = guard_key.bot_id,
                                "Circuit Breaker activado durante resolución prefetch: deteniendo cola."
                            );
                            state_clone.pending_playlists.remove(&guard_key);
                            break;
                        }
                        drop(driver);
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        let Some(_driver) =
                            lock_current(&state_clone, guard_key, &driver_clone, start_epoch).await
                        else {
                            break;
                        };
                        if let Some(mut list) = state_clone.pending_playlists.get_mut(&guard_key)
                            && !list.is_empty()
                        {
                            current_item = list.remove(0);
                            continue;
                        }
                    }
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stop_and_clear_cancel_waiting_loads() {
        for action in ["stop", "clear"] {
            let state = AppState::new();
            let key = PlayerKey::new(1, 2);
            let driver = Arc::new(Mutex::new(Driver::new(Default::default())));
            state.players.insert(key, driver.clone());
            let held = driver.lock().await;
            let epoch = state.current_epoch(key);
            let old = Lease::acquire(&state, key).unwrap();
            let payload = serde_json::from_value(
                serde_json::json!({"guild_id":1,"bot_id":2,"action":action}),
            )
            .unwrap();
            let control = player_control(State(state.clone()), Json(payload));
            tokio::pin!(control);
            assert!(futures_util::poll!(&mut control).is_pending());
            let waiting = lock_current(&state, key, &driver, epoch);
            tokio::pin!(waiting);
            assert!(futures_util::poll!(&mut waiting).is_pending());
            drop(held);
            let (result, stale) = tokio::join!(control, waiting);
            assert!(result.is_ok());
            assert!(stale.is_none());
            let current = Lease::acquire(&state, key).unwrap();
            drop(old);
            assert!(state.is_prefetching(key));
            drop(current);
            assert!(!state.is_prefetching(key));
        }
    }
}
