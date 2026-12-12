use super::*;
pub async fn player_eq(
    State(state): State<AppState>,
    Json(payload): Json<EqPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    let mut message = String::new();

    if let Some(ref preset) = payload.preset {
        match apply_preset_to_params(preset, &mut params) {
            Ok(desc) => message = format!("Preset '{}' aplicado: {}", preset, desc),
            Err(e) => return Err((StatusCode::BAD_REQUEST, Json(ApiResponse::err(e)))),
        }
    }

    if let Some(ref bands) = payload.bands {
        params.set_bands(bands);
        if message.is_empty() {
            message = format!("Se actualizaron {} bandas de ecualización", bands.len());
        }
    }

    if let Some(ref parametric) = payload.parametric {
        params.set_parametric_bands(parametric.clone());
        if message.is_empty() {
            message = format!(
                "Se configuraron {} bandas paramétricas / Mid-Side",
                parametric.len()
            );
        }
    }

    if let Some(ref dolby_gains) = payload.dolby_bands
        && dolby_gains.len() == 20
    {
        let mut gains = [0.0f32; 20];
        gains.copy_from_slice(&dolby_gains[..20]);
        let pb: Vec<crate::dsp::ParametricBand> = crate::dsp::DOLBY_DAX_FREQUENCIES
            .iter()
            .zip(gains.iter())
            .map(|(&freq, &gain_db)| crate::dsp::ParametricBand {
                freq,
                gain_db,
                q: 1.4,
                filter_type: "peaking".to_string(),
                channel: crate::dsp::EqChannel::Stereo,
            })
            .collect();
        params.set_parametric_bands(pb);
        if message.is_empty() {
            message = "Se aplicó curva Dolby DAX de 20 bandas críticas".to_string();
        }
    }

    if let Some(ref iso_gains) = payload.iso31_bands
        && iso_gains.len() == 31
    {
        let mut gains = [0.0f32; 31];
        gains.copy_from_slice(&iso_gains[..31]);
        let pb: Vec<crate::dsp::ParametricBand> = crate::dsp::ISO_31_FREQUENCIES
            .iter()
            .zip(gains.iter())
            .map(|(&freq, &gain_db)| crate::dsp::ParametricBand {
                freq,
                gain_db,
                q: 2.0,
                filter_type: "peaking".to_string(),
                channel: crate::dsp::EqChannel::Stereo,
            })
            .collect();
        params.set_parametric_bands(pb);
        if message.is_empty() {
            message = "Se aplicó ecualizador gráfico ISO de 31 bandas (1/3 octava)".to_string();
        }
    }

    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    let res = DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message,
    };

    Ok(Json(ApiResponse::ok(res)))
}

pub async fn player_dsp(
    State(state): State<AppState>,
    Json(payload): Json<DspPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    let mut message = String::new();

    if let Some(ref preset) = payload.preset {
        match apply_preset_to_params(preset, &mut params) {
            Ok(desc) => message = format!("Preset '{}' aplicado: {}", preset, desc),
            Err(e) => return Err((StatusCode::BAD_REQUEST, Json(ApiResponse::err(e)))),
        }
    }

    if let Some(spatial) = payload.spatial {
        params.set_spatial(spatial);
        if message.is_empty() {
            message = "Configuración espacial y 3D actualizada".to_string();
        }
    }

    if let Some(modulation) = payload.modulation {
        params.set_modulation(modulation);
        if message.is_empty() {
            message = "Configuración de modulación (8D/Tremolo/Vibrato) actualizada".to_string();
        }
    }

    if let Some(loudness) = payload.loudness {
        params.set_loudness(loudness);
        if message.is_empty() {
            message = "Normalización de volumen EBU R128 actualizada".to_string();
        }
    }

    if let Some(timescale) = payload.timescale {
        params.set_timescale(timescale);
        if message.is_empty() {
            message = "Ajuste de velocidad/pitch (Timescale) actualizado".to_string();
        }
    }

    if let Some(reverb) = payload.reverb {
        params.set_reverb(reverb);
        if message.is_empty() {
            message = "Configuración de reverb acústico FDN actualizada".to_string();
        }
    }

    if let Some(ref bands) = payload.bands {
        params.set_bands(bands);
    }

    if let Some(ref parametric) = payload.parametric {
        params.set_parametric_bands(parametric.clone());
    }

    if let Some(ref dolby_gains) = payload.dolby_bands
        && dolby_gains.len() == 20
    {
        let mut gains = [0.0f32; 20];
        gains.copy_from_slice(&dolby_gains[..20]);
        let pb: Vec<crate::dsp::ParametricBand> = crate::dsp::DOLBY_DAX_FREQUENCIES
            .iter()
            .zip(gains.iter())
            .map(|(&freq, &gain_db)| crate::dsp::ParametricBand {
                freq,
                gain_db,
                q: 1.4,
                filter_type: "peaking".to_string(),
                channel: crate::dsp::EqChannel::Stereo,
            })
            .collect();
        params.set_parametric_bands(pb);
    }

    if let Some(ref iso_gains) = payload.iso31_bands
        && iso_gains.len() == 31
    {
        let mut gains = [0.0f32; 31];
        gains.copy_from_slice(&iso_gains[..31]);
        let pb: Vec<crate::dsp::ParametricBand> = crate::dsp::ISO_31_FREQUENCIES
            .iter()
            .zip(gains.iter())
            .map(|(&freq, &gain_db)| crate::dsp::ParametricBand {
                freq,
                gain_db,
                q: 2.0,
                filter_type: "peaking".to_string(),
                channel: crate::dsp::EqChannel::Stereo,
            })
            .collect();
        params.set_parametric_bands(pb);
    }

    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    let res = DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message,
    };

    Ok(Json(ApiResponse::ok(res)))
}

pub async fn player_dsp_reverb(
    State(state): State<AppState>,
    Json(payload): Json<ReverbPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    params.set_reverb(payload.settings);
    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    Ok(Json(ApiResponse::ok(DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message: "Configuración de Reverb FDN actualizada".to_string(),
    })))
}

pub async fn player_dsp_spatial(
    State(state): State<AppState>,
    Json(payload): Json<SpatialPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    params.set_spatial(payload.settings);
    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    Ok(Json(ApiResponse::ok(DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message: "Configuración Espacial 3D actualizada".to_string(),
    })))
}

pub async fn player_dsp_timescale(
    State(state): State<AppState>,
    Json(payload): Json<TimescalePayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    params.set_timescale(payload.settings);
    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    Ok(Json(ApiResponse::ok(DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message: "Ajuste de Timescale (velocidad/pitch) actualizado".to_string(),
    })))
}

pub async fn player_dsp_loudness(
    State(state): State<AppState>,
    Json(payload): Json<LoudnessPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    params.set_loudness(payload.settings);
    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    Ok(Json(ApiResponse::ok(DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message: "Normalización de volumen EBU R128 actualizada".to_string(),
    })))
}

pub async fn player_dsp_modulation(
    State(state): State<AppState>,
    Json(payload): Json<ModulationPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    params.set_modulation(payload.settings);
    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    Ok(Json(ApiResponse::ok(DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message: "Efectos de modulación (8D/Chorus/Flanger/Phaser) actualizados".to_string(),
    })))
}

pub async fn player_dsp_reset(
    State(state): State<AppState>,
    Json(payload): Json<DspResetPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);
    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    params.replace_with(DspParams::default());
    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    Ok(Json(ApiResponse::ok(DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message: "Pipeline DSP restablecido a plano (bypass)".to_string(),
    })))
}

/// Crea o actualiza un preset personalizado copiando los DSP params actuales de un guild
pub async fn preset_save(
    State(state): State<AppState>,
    Json(payload): Json<PresetSavePayload>,
) -> Result<Json<ApiResponse<PresetInfo>>, ApiError> {
    let name = payload.name.trim().to_string();
    if name.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::err(
                "El nombre del preset no puede estar vacío",
            )),
        ));
    }

    // Copia los DSP params actuales del guild/bot, o usa defaults
    let params = if let Some(guild_id) = payload.guild_id {
        let player_key = state.resolve_player_key(guild_id, payload.bot_id);
        let dsp_params = state.get_dsp_params(player_key);
        match dsp_params.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    } else {
        crate::dsp::DspParams::default()
    };

    state.save_custom_preset(name.clone(), params.clone());

    let info = PresetInfo {
        name: name.clone(),
        description: payload.description,
        status: params.get_status(),
    };

    Ok(Json(ApiResponse::ok(info)))
}

/// Aplica un preset personalizado a un guild
pub async fn preset_apply(
    State(state): State<AppState>,
    Json(payload): Json<DspPayload>,
) -> Result<Json<ApiResponse<DspResponse>>, ApiError> {
    let preset_name = payload.preset.as_ref().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::err("Se requiere el campo 'preset'")),
        )
    })?;

    let player_key = state.resolve_player_key(payload.guild_id, payload.bot_id);
    let dsp_params = state.get_dsp_params(player_key);

    // Primero intenta preset personalizado, luego built-in
    let custom = state.get_custom_preset(preset_name);
    let (desc, new_params) = if let Some(cp) = &custom {
        (
            format!("Preset personalizado '{}' aplicado", preset_name),
            cp.clone(),
        )
    } else {
        let mut p = DspParams::default();
        let desc = apply_preset_to_params(preset_name, &mut p)
            .map_err(|err| (StatusCode::BAD_REQUEST, Json(ApiResponse::err(err))))?;
        (desc, p)
    };

    let mut params = match dsp_params.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    params.replace_with(new_params);

    let status = params.get_status();
    drop(params);
    state.persist_guild_settings();

    let res = DspResponse {
        guild_id: payload.guild_id,
        bot_id: Some(player_key.bot_id),
        status,
        message: desc,
    };

    Ok(Json(ApiResponse::ok(res)))
}

/// Lista todos los presets (del sistema y personalizados)
pub async fn preset_list(State(state): State<AppState>) -> Json<ApiResponse<PresetListResponse>> {
    let mut presets: Vec<PresetInfo> = Vec::new();

    // 1. Presets del sistema precalibrados (Dolby Atmos, HiFi, Studio)
    for (name, desc) in crate::dsp::presets::list_builtin_presets() {
        let mut params = DspParams::default();
        let _ = crate::dsp::apply_preset_to_params(name, &mut params);
        presets.push(PresetInfo {
            name: name.to_string(),
            description: Some(desc.to_string()),
            status: params.get_status(),
        });
    }

    // 2. Presets personalizados guardados por los usuarios
    for name in state.list_custom_presets() {
        if let Some(params) = state.get_custom_preset(&name) {
            presets.push(PresetInfo {
                name: name.clone(),
                description: Some("Preset personalizado del servidor".to_string()),
                status: params.get_status(),
            });
        }
    }

    let response = PresetListResponse {
        count: presets.len(),
        presets,
    };
    Json(ApiResponse::ok(response))
}

/// Elimina un preset personalizado
pub async fn preset_delete(
    State(state): State<AppState>,
    Json(payload): Json<PresetSavePayload>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let name = payload.name.trim().to_string();
    if state.delete_custom_preset(&name) {
        Ok(Json(ApiResponse::ok(())))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            Json(ApiResponse::err(format!("Preset '{}' no encontrado", name))),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preset_changes_and_reset_always_notify_decoder() {
        let state = AppState::new();
        let key = PlayerKey::new(1, 2);
        let params = state.get_dsp_params(key);
        for (index, name) in ["nightcore", "vaporwave"].into_iter().enumerate() {
            let payload =
                serde_json::from_value(serde_json::json!({"guild_id":1,"bot_id":2,"preset":name}))
                    .unwrap();
            assert!(
                preset_apply(State(state.clone()), Json(payload))
                    .await
                    .is_ok()
            );
            assert_eq!(params.read().unwrap().version, index as u64 + 1);
        }
        let payload = DspResetPayload {
            guild_id: 1,
            bot_id: Some(2),
        };
        assert!(player_dsp_reset(State(state), Json(payload)).await.is_ok());
        assert_eq!(params.read().unwrap().version, 3);
    }
}
