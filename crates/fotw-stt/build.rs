fn main() {
    #[cfg(feature = "local-whisper")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=native/music_classifier.m");
        cc::Build::new()
            .file("native/music_classifier.m")
            .flag("-fobjc-arc")
            .compile("fotw_music_classifier");
        for framework in ["Foundation", "AVFAudio", "CoreMedia", "SoundAnalysis"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
