use crate::usecases;
use crate::usecases::vanilla_performance::{self, Play, PlayResult};
use crate::{api::error::AppResult, context::Context};
use akatsuki_pp_rs::model::mode::GameMode;
use akatsuki_pp_rs::{any::PerformanceAttributes, Beatmap};
use anyhow::{anyhow, Context as _};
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
    pub total_score: Option<i64>,
}

/// Each play can take a download of its beatmap from osu!, whose request limit all of Akatsuki shares.
/// Our services ask for at most 5 at once.
const MAX_PLAYS: usize = 10;

#[derive(serde::Deserialize)]
#[serde(try_from = "Vec<CalculateRequest>")]
struct RequestedPlays(Vec<CalculateRequest>);

impl TryFrom<Vec<CalculateRequest>> for RequestedPlays {
    type Error = String;

    fn try_from(plays: Vec<CalculateRequest>) -> Result<Self, Self::Error> {
        if plays.len() > MAX_PLAYS {
            return Err(format!("you can ask for at most {MAX_PLAYS} plays at once"));
        }
        Ok(Self(plays))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CalculateResponse {
    pub stars: f32,
    pub pp: f32,
    pub ar: f32,
    pub od: f32,
    pub max_combo: i32,
    /// The play's real total score, since osu! sends it wrapped to 32 bits: see `usecases::total_score`. Only for
    /// vanilla plays with their own hit counts.
    pub total_score: Option<i64>,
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

    relax_response(&beatmap_bytes, request)
}

fn relax_response(
    beatmap_bytes: &[u8],
    request: &CalculateRequest,
) -> anyhow::Result<CalculateResponse> {
    let beatmap = Beatmap::from_bytes(beatmap_bytes)?;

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
        total_score: None,
    })
}

async fn calculate_rosu_pp(
    request: &CalculateRequest,
    context: Arc<Context>,
) -> anyhow::Result<CalculateResponse> {
    let beatmap_bytes =
        usecases::beatmaps::fetch_beatmap_osu_file(request.beatmap_id, context).await?;

    relax_or_autopilot_response(&beatmap_bytes, request)
}

fn relax_or_autopilot_response(
    beatmap_bytes: &[u8],
    request: &CalculateRequest,
) -> anyhow::Result<CalculateResponse> {
    let beatmap = Beatmap::from_bytes(beatmap_bytes)?;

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
            total_score: None,
        },
        PerformanceAttributes::Taiko(result) => CalculateResponse {
            stars,
            pp,
            ar: 0.0,
            od: 0.0,
            max_combo: result.difficulty.max_combo as i32,
            total_score: None,
        },
        PerformanceAttributes::Catch(result) => CalculateResponse {
            stars,
            pp,
            ar: 0.0,
            od: 0.0,
            max_combo: result.difficulty.max_combo() as i32,
            total_score: None,
        },
        PerformanceAttributes::Mania(result) => CalculateResponse {
            stars,
            pp,
            ar: 0.0,
            od: 0.0,
            max_combo: result.difficulty.max_combo as i32,
            total_score: None,
        },
    })
}

async fn calculate_vanilla_pp(
    request: &CalculateRequest,
    play: &Play,
    context: Arc<Context>,
) -> anyhow::Result<CalculateResponse> {
    let beatmap_bytes =
        usecases::beatmaps::fetch_beatmap_osu_file(request.beatmap_id, context).await?;

    vanilla_response(&beatmap_bytes, request.mode, play)
}

fn vanilla_response(
    beatmap_bytes: &[u8],
    play_mode: i32,
    play: &Play,
) -> anyhow::Result<CalculateResponse> {
    let beatmap = vanilla_pp::Beatmap::from_bytes(beatmap_bytes)?;
    let difficulty = vanilla_performance::difficulty(&beatmap, play_mode, play.mods)?;
    let total_score = play.real_total_score(&difficulty);
    let play = match total_score {
        Some(real) => &play.with_total_score(real),
        None => play,
    };
    let result = vanilla_performance::performance(difficulty, play);

    let (ar, od) = match &result {
        vanilla_pp::any::PerformanceAttributes::Osu(_) => {
            let adjusted = beatmap
                .attributes()
                .mods(play.mods)
                .build()
                .apply_clock_rate();
            (adjusted.ar as f32, adjusted.od as f32)
        }
        _ => (0.0, 0.0),
    };

    Ok(CalculateResponse {
        stars: vanilla_performance::stored_value(result.stars()),
        pp: vanilla_performance::stored_value(result.pp()),
        ar,
        od,
        max_combo: result.max_combo() as i32,
        total_score,
    })
}

impl CalculateRequest {
    /// The vanilla play this request describes: its own hit counts and total score when it has
    /// all of them, otherwise its accuracy.
    fn vanilla_play(&self) -> Option<Play> {
        let hit_counts = || {
            Some(PlayResult::HitCounts {
                n300: self.count_300? as u32,
                n100: self.count_100? as u32,
                n50: self.count_50? as u32,
                n_geki: self.count_geki? as u32,
                n_katu: self.count_katu? as u32,
                total_score: self.total_score?,
            })
        };
        let accuracy = || Some(PlayResult::Accuracy(self.accuracy? as f64));

        Some(Play {
            mods: self.mods as u32,
            max_combo: self.max_combo as u32,
            misses: self.miss_count as u32,
            result: hit_counts().or_else(accuracy)?,
        })
    }
}

pub const RX: i32 = 1 << 7;
pub const AP: i32 = 1 << 13;

#[derive(Debug, PartialEq)]
enum Calculator {
    /// osu!standard relax: `osu_2019`
    StandardRelax,
    /// Relax taiko and catch, and autopilot: akatsuki-pp
    RelaxOrAutopilot,
    /// Plays without relax or autopilot: osu!'s live calculation
    Vanilla,
}

fn calculator(mode: i32, mods: i32) -> Calculator {
    if mods & RX > 0 && mode == 0 {
        Calculator::StandardRelax
    } else if mods & (RX | AP) > 0 {
        Calculator::RelaxOrAutopilot
    } else {
        Calculator::Vanilla
    }
}

/// What a play without misses gives. The calculators limit the combo to the beatmap's.
pub fn full_combo(
    beatmap_bytes: &[u8],
    mode: i32,
    mods: i32,
    accuracy: f32,
) -> anyhow::Result<CalculateResponse> {
    let request = CalculateRequest {
        beatmap_id: 0,
        beatmap_md5: String::new(),
        mode,
        mods,
        max_combo: i32::MAX,
        accuracy: Some(accuracy),
        count_300: None,
        count_100: None,
        count_50: None,
        count_geki: None,
        count_katu: None,
        miss_count: 0,
        total_score: None,
    };
    match calculator(mode, mods) {
        Calculator::Vanilla => {
            let play = request.vanilla_play().context("the play has no result")?;
            vanilla_response(beatmap_bytes, mode, &play)
        }
        Calculator::StandardRelax => relax_response(beatmap_bytes, &request),
        Calculator::RelaxOrAutopilot => relax_or_autopilot_response(beatmap_bytes, &request),
    }
}

async fn calculate_play(
    Extension(ctx): Extension<Arc<Context>>,
    Json(RequestedPlays(requests)): Json<RequestedPlays>,
) -> AppResult<impl IntoResponse> {
    let mut results = Vec::new();

    for request in requests {
        // Relax and autopilot use the accuracy when there is one, vanilla its hit counts.
        let calculator = calculator(request.mode, request.mods);
        let raw_result = if calculator == Calculator::Vanilla {
            let Some(play) = request.vanilla_play() else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    "you must pass accuracy or hit results (count_300, count_100, count_50, count_geki, count_katu, total_score)",
                )
                    .into_response());
            };

            calculate_vanilla_pp(&request, &play, ctx.clone()).await
        } else {
            let have_hit_statistics = request.count_300.is_some()
                && request.count_100.is_some()
                && request.count_50.is_some();

            if request.accuracy.is_none() && !have_hit_statistics {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    "you must pass accuracy or hit results",
                )
                    .into_response());
            }

            if calculator == Calculator::StandardRelax {
                calculate_relax_pp(&request, ctx.clone()).await
            } else {
                calculate_rosu_pp(&request, ctx.clone()).await
            }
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
    use super::{
        calculator, vanilla_response, CalculateRequest, Calculator, RequestedPlays, AP, RX,
    };
    use crate::usecases::vanilla_performance::{Play, PlayResult};
    use axum::{body::Body, http::Request, routing::post, Json, Router};
    use reqwest::StatusCode;
    use tower::ServiceExt;

    /// A small osu!standard map written for these tests: streams, jumps, sliders and a spinner.
    const SYNTHETIC_MAP: &[u8] = include_bytes!("../../../tests/data/synthetic.osu");

    const KEY_4: u32 = 1 << 15;

    fn perfect_play(mods: u32, max_combo: u32) -> Play {
        Play {
            mods,
            max_combo,
            misses: 0,
            result: PlayResult::Accuracy(100.0),
        }
    }

    // osu!'s values for these plays: osu-tools `simulate mania synthetic.osu -m CL [-m 4K]`.
    #[test]
    fn converts_take_their_key_mod() {
        let four_keys = vanilla_response(SYNTHETIC_MAP, 3, &perfect_play(KEY_4, 153)).unwrap();
        assert_eq!(
            (four_keys.stars, four_keys.pp, four_keys.max_combo),
            (2.52, 53.96, 153)
        );

        let default_keys = vanilla_response(SYNTHETIC_MAP, 3, &perfect_play(0, 213)).unwrap();
        assert_eq!(
            (default_keys.stars, default_keys.pp, default_keys.max_combo),
            (3.25, 97.35, 213)
        );
    }

    fn request(mode: i32, accuracy: Option<f32>, hits: Option<[i32; 6]>) -> CalculateRequest {
        let hit = |i: usize| hits.map(|hits| hits[i]);
        CalculateRequest {
            beatmap_id: 0,
            beatmap_md5: String::new(),
            mode,
            mods: 0,
            max_combo: 0,
            accuracy,
            count_300: hit(0),
            count_100: hit(1),
            count_50: hit(2),
            count_geki: hit(3),
            count_katu: hit(4),
            miss_count: 0,
            total_score: hit(5).map(i64::from),
        }
    }

    async fn status_for(plays: usize) -> StatusCode {
        let app = Router::new().route("/", post(|_: Json<RequestedPlays>| async {}));
        let plays: Vec<_> = (0..plays).map(|_| request(0, Some(100.0), None)).collect();
        let request = Request::post("/")
            .header("Content-Type", "application/json")
            .body(Body::from(serde_json::to_vec(&plays).unwrap()))
            .unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn refuses_more_than_10_plays_at_once() {
        assert_eq!(status_for(10).await, StatusCode::OK);
        assert_eq!(status_for(11).await, StatusCode::BAD_REQUEST);
    }

    // osu!'s value: `simulate mania synthetic.osu -m CL --greats 30 --goods 10 --oks 5 --mehs 2 --misses 3`
    #[test]
    fn mania_plays_count_their_320s_and_200s() {
        let mut request = request(3, Some(90.0), Some([30, 5, 2, 108, 10, 0]));
        request.miss_count = 3;
        let play = request.vanilla_play().unwrap();

        let response = vanilla_response(SYNTHETIC_MAP, 3, &play).unwrap();
        assert_eq!((response.stars, response.pp), (3.25, 54.99));
    }

    // osu!'s values: `simulate osu synthetic.osu -m CL --combo 60 --goods 5 --mehs 1 --misses 1
    // --legacy-total-score 500000`, which gives 343.37 pp without the total score.
    #[test]
    fn standard_plays_estimate_slider_breaks_from_their_total_score() {
        let mut request = request(0, Some(95.0), Some([90, 5, 1, 0, 0, 500_000]));
        request.max_combo = 60;
        request.miss_count = 1;
        let play = request.vanilla_play().unwrap();

        let response = vanilla_response(SYNTHETIC_MAP, 0, &play).unwrap();
        assert_eq!((response.stars, response.pp), (7.76, 357.3));
    }

    #[test]
    fn vanilla_plays_use_all_their_hit_results_or_else_their_accuracy() {
        let with_hits = request(0, Some(95.0), Some([90, 5, 1, 0, 0, 500_000]));
        assert!(matches!(
            with_hits.vanilla_play().unwrap().result,
            PlayResult::HitCounts { .. }
        ));

        let mut partial_hits = with_hits;
        partial_hits.total_score = None;
        assert!(matches!(
            partial_hits.vanilla_play().unwrap().result,
            PlayResult::Accuracy(_)
        ));

        partial_hits.accuracy = None;
        assert!(partial_hits.vanilla_play().is_none());
    }

    #[test]
    fn only_relax_and_autopilot_leave_osus_calculation() {
        for mode in 0..4 {
            assert_eq!(calculator(mode, 0), Calculator::Vanilla);
            assert_eq!(calculator(mode, 1 << 15), Calculator::Vanilla);
        }
        assert_eq!(calculator(0, RX), Calculator::StandardRelax);
        assert_eq!(calculator(1, RX), Calculator::RelaxOrAutopilot);
        assert_eq!(calculator(2, RX), Calculator::RelaxOrAutopilot);
        assert_eq!(calculator(0, AP), Calculator::RelaxOrAutopilot);
    }

    // The map's own OverallDifficulty is 8, ApproachRate 9.
    #[test]
    fn standard_plays_report_the_maps_od_and_ar_adjusted_for_mods() {
        let plain = vanilla_response(SYNTHETIC_MAP, 0, &perfect_play(0, 105)).unwrap();
        assert_eq!((plain.od, plain.ar), (8.0, 9.0));
    }
}
