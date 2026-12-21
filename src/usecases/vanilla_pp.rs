use anyhow::anyhow;
use vanilla_pp::model::mode::GameMode;

/// The vanilla calculator's mode for an Akatsuki play mode.
pub fn game_mode(play_mode: i32) -> anyhow::Result<GameMode> {
    match play_mode {
        0 => Ok(GameMode::Osu),
        1 => Ok(GameMode::Taiko),
        2 => Ok(GameMode::Catch),
        3 => Ok(GameMode::Mania),
        _ => Err(anyhow!("unknown play mode {play_mode}")),
    }
}
