//! Foreground game detection for the opt-in auto-boost. Pure:
//! a path in, a verdict out. The list is deliberately small and
//! conservative — a wrong guess would boost the wrong app, and
//! the feature is off by default anyway.

/// Executables that are games and nothing else. Matched on the
/// file name, lowercased.
const GAME_EXES: &[&str] = &[
    "cs2.exe",
    "csgo.exe",
    "dota2.exe",
    "valorant.exe",
    "valorant-win64-shipping.exe",
    "fortniteclient-win64-shipping.exe",
    "r5apex.exe",
    "r5apex_dx12.exe",
    "gta5.exe",
    "gtav.exe",
    "rdr2.exe",
    "cyberpunk2077.exe",
    "witcher3.exe",
    "eldenring.exe",
    "league of legends.exe",
    "leagueclient.exe",
    "overwatch.exe",
    "overwatch2.exe",
    "destiny2.exe",
    "warframe.x64.exe",
    "minecraft.windows.exe",
    "rocketleague.exe",
    "rainbow six.exe",
    "rainbowsix.exe",
    "r6siege.exe",
    "pubg.exe",
    "tslgame.exe",
    "bf2042.exe",
    "battlefield2042.exe",
    "fifa23.exe",
    "fc24.exe",
    "fc25.exe",
    "nba2k24.exe",
    "nba2k25.exe",
    "eafc24.exe",
    "heroesofnewerth.exe",
    "starcraft ii.exe",
    "sc2.exe",
    "diablo iv.exe",
    "diabloiv.exe",
    "pathofexile.exe",
    "pathofexile2.exe",
    "rustclient.exe",
    "dayz.exe",
    "arkascended.exe",
    "arksurvivalevolved.exe",
    "terraria.exe",
    "stardew valley.exe",
    "hollow_knight.exe",
    "celeste.exe",
];

/// Folders that mean "this is a game install", checked against
/// the lowercased path.
const GAME_DIRS: &[&str] = &[
    "\\steamapps\\common\\",
    "\\epic games\\",
    "\\gog games\\",
    "\\gog galaxy\\games\\",
    "\\riot games\\",
    "\\battle.net\\",
    "\\xboxgames\\",
    "\\ea games\\",
    "\\ubisoft game launcher\\games\\",
];

/// Is this executable a game? `path` is the full image path.
pub fn is_game(path: &str) -> bool {
    let lower = path.to_lowercase();
    if lower.is_empty() {
        return false;
    }
    let name = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    if GAME_EXES.contains(&name) {
        return true;
    }
    // Java-edition Minecraft is javaw.exe; any other Java app
    // must not count, so the path has to say minecraft too.
    if name == "javaw.exe" && lower.contains("minecraft") {
        return true;
    }
    // A launcher is not a game: boosting it would boost the store
    // window, not the game running under it.
    if is_launcher(name) {
        return false;
    }
    GAME_DIRS.iter().any(|d| lower.contains(d))
}

fn is_launcher(name: &str) -> bool {
    const LAUNCHERS: &[&str] = &[
        "steam.exe",
        "steamwebhelper.exe",
        "epicgameslauncher.exe",
        "galaxyclient.exe",
        "battle.net.exe",
        "riotclient.exe",
        "riotclientux.exe",
        "eadesktop.exe",
        "ubisoftconnect.exe",
        "upc.exe",
        "origin.exe",
        "xboxapp.exe",
        "gamingservices.exe",
    ];
    LAUNCHERS.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_games_match_by_name() {
        assert!(is_game("C:\\Program Files (x86)\\Steam\\steamapps\\common\\Counter-Strike Global Offensive\\game\\bin\\win64\\cs2.exe"));
        assert!(is_game(
            "D:\\Games\\Cyberpunk 2077\\bin\\x64\\Cyberpunk2077.exe"
        ));
        assert!(is_game(
            "C:\\Riot Games\\League of Legends\\League of Legends.exe"
        ));
    }

    #[test]
    fn game_folders_match_even_for_unknown_names() {
        assert!(is_game(
            "D:\\SteamLibrary\\steamapps\\common\\Some Indie Game\\game.exe"
        ));
        assert!(is_game("C:\\Program Files\\Epic Games\\SomeTitle\\Binaries\\Win64\\SomeTitle-Win64-Shipping.exe"));
    }

    #[test]
    fn launchers_and_ordinary_apps_do_not_match() {
        assert!(!is_game("C:\\Program Files (x86)\\Steam\\steam.exe"));
        assert!(!is_game(
            "C:\\Program Files (x86)\\Steam\\bin\\cef\\cef.win7x64\\steamwebhelper.exe"
        ));
        assert!(!is_game(
            "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"
        ));
        assert!(!is_game("C:\\Windows\\explorer.exe"));
        assert!(!is_game(""));
        assert!(is_game(
            "C:\\Users\\x\\AppData\\Roaming\\.minecraft\\runtime\\javaw.exe"
        ));
        assert!(!is_game("C:\\Program Files\\Java\\bin\\javaw.exe"));
    }

    #[test]
    fn a_launcher_inside_a_game_folder_is_still_a_launcher() {
        // Epic installs its launcher under "Epic Games", which is
        // also a game folder prefix.
        assert!(!is_game("C:\\Program Files\\Epic Games\\Launcher\\Portal\\Binaries\\Win64\\EpicGamesLauncher.exe"));
    }

    #[test]
    fn case_does_not_matter() {
        assert!(is_game("C:\\STEAMAPPS\\COMMON\\X\\CS2.EXE"));
        assert!(!is_game("C:\\PROGRAM FILES\\STEAM\\STEAM.EXE"));
    }
}
