use crate::usecases;
use crate::{api::error::AppResult, context::Context};
use akatsuki_pp_rs::model::mode::GameMode;
use akatsuki_pp_rs::{any::PerformanceAttributes, Beatmap};
use anyhow::anyhow;
use axum::response::IntoResponse;
use axum::{extract::Extension, routing::post, Json, Router};
use reqwest::StatusCode;
use std::sync::Arc;

pub fn router() -> Router {
    Router::new().route("/api/v1/calculate", post(calculate_play))
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CalculateRequest {
    pub beatmap_id: i32,
    pub beatmap_md5: String,
    pub mode: i32,
    pub mods: i32,
    pub max_combo: i32,
    pub accuracy: Option<f32>,
    pub count_300: Option<i32>,
    pub count_100: Option<i32>,
    pub count_50: Option<i32>,
    pub count_geki: Option<i32>,
    pub count_katu: Option<i32>,
    pub miss_count: i32,
    /// The play's osu!stable total score. Vanilla osu!standard pp estimates slider breaks from it.
    pub total_score: Option<i32>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CalculateResponse {
    pub stars: f32,
    pub pp: f32,
    pub ar: f32,
    pub od: f32,
    pub max_combo: i32,
}

fn round(x: f32, decimals: u32) -> f32 {
    let y = 10i32.pow(decimals) as f32;
    (x * y).round() / y
}

async fn calculate_relax_pp(
    request: &CalculateRequest,
    context: Arc<Context>,
) -> anyhow::Result<CalculateResponse> {
    let beatmap_bytes =
        usecases::beatmaps::fetch_beatmap_osu_file(request.beatmap_id, context).await?;
    let beatmap = Beatmap::from_bytes(&beatmap_bytes)?;

    let mut calculate = akatsuki_pp_rs::osu_2019::OsuPP::from_map(&beatmap)
        .mods(request.mods as u32)
        .combo(request.max_combo as u32);

    calculate = calculate.misses(request.miss_count as u32);
    if request.accuracy.is_some() {
        calculate = calculate.accuracy(request.accuracy.unwrap());
    } else {
        calculate = calculate
            .n300(request.count_300.unwrap() as u32)
            .n100(request.count_100.unwrap() as u32)
            .n50(request.count_50.unwrap() as u32);
    }

    let result = calculate.calculate();

    let mut pp = round(result.pp as f32, 2);
    if pp.is_infinite() || pp.is_nan() {
        log::warn!("Calculated pp is infinite or NaN, setting to 0");
        pp = 0.0;
    }

    let mut stars = round(result.difficulty.stars as f32, 2);
    if stars.is_infinite() || stars.is_nan() {
        log::warn!("Calculated star rating is infinite or NaN, setting to 0");
        stars = 0.0;
    }

    Ok(CalculateResponse {
        stars,
        pp,
        ar: result.difficulty.ar as f32,
        od: result.difficulty.od as f32,
        max_combo: result.difficulty.max_combo as i32,
    })
}

async fn calculate_rosu_pp(
    request: &CalculateRequest,
    context: Arc<Context>,
) -> anyhow::Result<CalculateResponse> {
    let beatmap_bytes =
        usecases::beatmaps::fetch_beatmap_osu_file(request.beatmap_id, context).await?;
    let beatmap = Beatmap::from_bytes(&beatmap_bytes)?;

    let mut calculate = beatmap
        .performance()
        .try_mode(match request.mode {
            0 => GameMode::Osu,
            1 => GameMode::Taiko,
            2 => GameMode::Catch,
            3 => GameMode::Mania,
            _ => unreachable!(),
        })
        .map_err(|_| {
            anyhow!(
                "failed to set mode {} for beatmap {}",
                request.mode,
                request.beatmap_id
            )
        })?
        .mods(request.mods as u32)
        .lazer(false)
        .combo(request.max_combo as u32);

    calculate = calculate.misses(request.miss_count as u32);
    if request.accuracy.is_some() {
        calculate = calculate.accuracy(request.accuracy.unwrap() as f64);
    } else {
        calculate = calculate
            .n300(request.count_300.unwrap() as u32)
            .n100(request.count_100.unwrap() as u32)
            .n50(request.count_50.unwrap() as u32);
    }

    let result = calculate.calculate();

    let mut pp = round(result.pp() as f32, 2);
    if pp.is_infinite() || pp.is_nan() {
        log::warn!("Calculated pp is infinite or NaN, setting to 0");
        pp = 0.0;
    }

    let mut stars = round(result.stars() as f32, 2);
    if stars.is_infinite() || stars.is_nan() {
        log::warn!("Calculated star rating is infinite or NaN, setting to 0");
        stars = 0.0;
    }

    Ok(match result {
        PerformanceAttributes::Osu(result) => CalculateResponse {
            stars,
            pp,
            ar: result.difficulty.ar as f32,
            od: result.difficulty.od as f32,
            max_combo: result.difficulty.max_combo as i32,
        },
        PerformanceAttributes::Taiko(result) => CalculateResponse {
            stars,
            pp,
            ar: 0.0,
            od: 0.0,
            max_combo: result.difficulty.max_combo as i32,
        },
        PerformanceAttributes::Catch(result) => CalculateResponse {
            stars,
            pp,
            ar: 0.0,
            od: 0.0,
            max_combo: result.difficulty.max_combo() as i32,
        },
        PerformanceAttributes::Mania(result) => CalculateResponse {
            stars,
            pp,
            ar: 0.0,
            od: 0.0,
            max_combo: result.difficulty.max_combo as i32,
        },
    })
}

async fn calculate_vanilla_pp(
    request: &CalculateRequest,
    context: Arc<Context>,
) -> anyhow::Result<CalculateResponse> {
    let beatmap_bytes =
        usecases::beatmaps::fetch_beatmap_osu_file(request.beatmap_id, context).await?;

    vanilla_performance(&beatmap_bytes, request)
}

/// Vanilla pp, as osu! computes it for stable scores.
fn vanilla_performance(
    beatmap_bytes: &[u8],
    request: &CalculateRequest,
) -> anyhow::Result<CalculateResponse> {
    let beatmap = vanilla_pp::Beatmap::from_bytes(beatmap_bytes)?;

    // Mods before the mode: converting to mania applies its key mods.
    let mut calculate = beatmap
        .performance()
        .mods(request.mods as u32)
        .try_mode(usecases::vanilla_pp::game_mode(request.mode)?)
        .map_err(|_| {
            anyhow!(
                "failed to set mode {} for beatmap {}",
                request.mode,
                request.beatmap_id
            )
        })?
        .lazer(false)
        .combo(request.max_combo as u32)
        .misses(request.miss_count as u32);

    calculate = match request.accuracy {
        Some(accuracy) => calculate.accuracy(accuracy as f64),
        None => calculate
            .n300(request.count_300.unwrap() as u32)
            .n100(request.count_100.unwrap() as u32)
            .n50(request.count_50.unwrap() as u32),
    };
    if let Some(count_geki) = request.count_geki {
        calculate = calculate.n_geki(count_geki as u32);
    }
    if let Some(count_katu) = request.count_katu {
        calculate = calculate.n_katu(count_katu as u32);
    }
    if let Some(total_score) = request.total_score {
        calculate = calculate.legacy_total_score(total_score as u32);
    }

    let result = calculate.calculate();

    let (ar, od) = match &result {
        vanilla_pp::any::PerformanceAttributes::Osu(osu) => {
            (osu.difficulty.ar as f32, osu.difficulty.od() as f32)
        }
        _ => (0.0, 0.0),
    };

    Ok(CalculateResponse {
        stars: finite_or_zero(round(result.stars() as f32, 2), "star rating"),
        pp: finite_or_zero(round(result.pp() as f32, 2), "pp"),
        ar,
        od,
        max_combo: result.max_combo() as i32,
    })
}

fn finite_or_zero(value: f32, name: &str) -> f32 {
    if value.is_finite() {
        value
    } else {
        log::warn!("Calculated {name} is infinite or NaN, setting to 0");
        0.0
    }
}

const RX: i32 = 1 << 7;
const AP: i32 = 1 << 13;

async fn calculate_play(
    Extension(ctx): Extension<Arc<Context>>,
    Json(requests): Json<Vec<CalculateRequest>>,
) -> AppResult<impl IntoResponse> {
    let mut results = Vec::new();

    for request in requests {
        let have_hit_statistics = request.count_300.is_some()
            && request.count_100.is_some()
            && request.count_50.is_some();
        let have_accuracy = request.accuracy.is_some();

        if (!have_accuracy && !have_hit_statistics) || (have_accuracy && have_hit_statistics) {
            return Ok((
                StatusCode::BAD_REQUEST,
                "you must pass accuracy OR hit results",
            )
                .into_response());
        }

        let raw_result = if request.mods & RX > 0 && request.mode == 0 {
            calculate_relax_pp(&request, ctx.clone()).await
        } else if request.mods & (RX | AP) > 0 {
            calculate_rosu_pp(&request, ctx.clone()).await
        } else {
            calculate_vanilla_pp(&request, ctx.clone()).await
        };

        let result = match raw_result {
            Ok(result) => result,
            Err(e) => {
                log::error!(
                    beatmap_id = request.beatmap_id,
                    error = e.to_string();
                    "Performance calculation failed for beatmap",
                );

                return Err(e.into());
            }
        };

        log::info!(
            performance_points = result.pp,
            star_rating = result.stars,
            beatmap_id = request.beatmap_id;
            "Calculated performance for beatmap.",
        );
        results.push(result);
    }

    Ok(Json(results).into_response())
}

#[cfg(test)]
mod tests {
    use super::{vanilla_performance, CalculateRequest};

    /// A small osu!standard map written for these tests: streams, jumps, sliders and a spinner.
    const SYNTHETIC_MAP: &[u8] = include_bytes!("../../../tests/data/synthetic.osu");

    const KEY_4: i32 = 1 << 15;

    fn perfect_mania_play(mods: i32, max_combo: i32) -> CalculateRequest {
        CalculateRequest {
            beatmap_id: 0,
            beatmap_md5: String::new(),
            mode: 3,
            mods,
            max_combo,
            accuracy: Some(100.0),
            count_300: None,
            count_100: None,
            count_50: None,
            count_geki: None,
            count_katu: None,
            miss_count: 0,
            total_score: None,
        }
    }

    // osu!'s values for these plays: osu-tools `simulate mania synthetic.osu -m CL [-m 4K]`.
    #[test]
    fn converts_take_their_key_mod() {
        let four_keys =
            vanilla_performance(SYNTHETIC_MAP, &perfect_mania_play(KEY_4, 153)).unwrap();
        assert_eq!(
            (four_keys.stars, four_keys.pp, four_keys.max_combo),
            (2.52, 53.96, 153)
        );

        let default_keys = vanilla_performance(SYNTHETIC_MAP, &perfect_mania_play(0, 213)).unwrap();
        assert_eq!(
            (default_keys.stars, default_keys.pp, default_keys.max_combo),
            (3.25, 97.35, 213)
        );
    }
}
