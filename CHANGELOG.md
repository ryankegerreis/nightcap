# Changelog

## [0.3.2](https://github.com/ryankegerreis/nightcap/compare/v0.3.1...v0.3.2) (2026-12-25)


### Bug Fixes

* close windows on Wayland and restore volume on the original Linux output ([#59](https://github.com/ryankegerreis/nightcap/issues/59)) ([9cbdb38](https://github.com/ryankegerreis/nightcap/commit/9cbdb3853acf2a9d3fed8f521b24d146f3ca77d4))
* preserve audio balance and restore levels on the original devices ([#67](https://github.com/ryankegerreis/nightcap/issues/67)) ([6f56190](https://github.com/ryankegerreis/nightcap/commit/6f56190a1efc2bfb07ff1715a548875ed787febc))
* restore levels when stopped mid-fade, and use far less CPU and memory ([#62](https://github.com/ryankegerreis/nightcap/issues/62)) ([cc70374](https://github.com/ryankegerreis/nightcap/commit/cc70374db9bcc1bea995247435afd064a0f8c83b))

## [0.3.1](https://github.com/ryankegerreis/nightcap/compare/v0.3.0...v0.3.1) (2026-12-14)


### Performance

* skip unchanged whole-percent CLI volume writes ([#51](https://github.com/ryankegerreis/nightcap/issues/51)) ([5248220](https://github.com/ryankegerreis/nightcap/commit/524822059a5b555d4b948a350f7a1967b4df3a35))

## [0.3.0](https://github.com/ryankegerreis/nightcap/compare/v0.2.3...v0.3.0) (2026-12-07)


### Features

* dim external monitors over DDC/CI on Linux ([#45](https://github.com/ryankegerreis/nightcap/issues/45)) ([3b3ab69](https://github.com/ryankegerreis/nightcap/commit/3b3ab69edecb832a1a034c74eca6ea97f2bcb2c6))
* dim the screen on Wayland with a layer-shell overlay ([#46](https://github.com/ryankegerreis/nightcap/issues/46)) ([89f0804](https://github.com/ryankegerreis/nightcap/commit/89f080454243589f354b4fc7b986aa65dc4319f2))


### Bug Fixes

* bound update-check curl process and disallow unbounded command calls ([#34](https://github.com/ryankegerreis/nightcap/issues/34)) ([76bf337](https://github.com/ryankegerreis/nightcap/commit/76bf337653b2fcbba77a698d5197e35bf261a845))

## [0.2.3](https://github.com/ryankegerreis/nightcap/compare/v0.2.2...v0.2.3) (2026-11-27)


### Bug Fixes

* keep preferences, the overlay, power requests and relaunches reliable ([#32](https://github.com/ryankegerreis/nightcap/issues/32)) ([6a16216](https://github.com/ryankegerreis/nightcap/commit/6a16216a95677aeec5e8efa7825983edc0d20fd6))

## [0.2.2](https://github.com/ryankegerreis/nightcap/compare/v0.2.1...v0.2.2) (2026-11-18)


### Bug Fixes

* open settings without a one-second delay on macOS ([#30](https://github.com/ryankegerreis/nightcap/issues/30)) ([d438206](https://github.com/ryankegerreis/nightcap/commit/d438206432be1d19b8e0c774c0f0d9405695859e))

## [0.2.1](https://github.com/ryankegerreis/nightcap/compare/v0.2.0...v0.2.1) (2026-11-18)


### Bug Fixes

* keep dimming reliable when a display or overlay fails ([#28](https://github.com/ryankegerreis/nightcap/issues/28)) ([4c159b5](https://github.com/ryankegerreis/nightcap/commit/4c159b516b56cbe0e9731a012e9f61aa3d2608f2))
* keep linux dimming overlays from blocking clicks ([#26](https://github.com/ryankegerreis/nightcap/issues/26)) ([dc763a5](https://github.com/ryankegerreis/nightcap/commit/dc763a5d6aa63e20ea07edbe887c444b94ba2806))

## [0.2.0](https://github.com/ryankegerreis/nightcap/compare/v0.1.2...v0.2.0) (2026-11-18)


### Features

* show when a new version is available ([4027b0f](https://github.com/ryankegerreis/nightcap/commit/4027b0f0cdb59236289291f4b99594d3a6bdaa4f))

## [0.1.2](https://github.com/ryankegerreis/nightcap/compare/v0.1.1...v0.1.2) (2026-11-17)


### Bug Fixes

* harden macOS device restoration, controls and bundle cleanup ([1e35fa3](https://github.com/ryankegerreis/nightcap/commit/1e35fa39f1f4fd24f2e0156fc838caa76278be68))
* make windows startup, dimming and restoration reliable ([#7](https://github.com/ryankegerreis/nightcap/issues/7)) ([4ba0d42](https://github.com/ryankegerreis/nightcap/commit/4ba0d42516b7f55ffe04790504b2925dcab7e487))
* make windows tray, dimming and relaunch reliable ([#10](https://github.com/ryankegerreis/nightcap/issues/10)) ([9c439dd](https://github.com/ryankegerreis/nightcap/commit/9c439ddf8da12132d3f7b35bc27d4ff0d98f55be))
* open settings on the main window's desktop and display ([#6](https://github.com/ryankegerreis/nightcap/issues/6)) ([2733d00](https://github.com/ryankegerreis/nightcap/commit/2733d006dbb7d8ece6c1ed993adf0cce49a00b39))


### Performance

* use less memory and stop polling while idle ([#5](https://github.com/ryankegerreis/nightcap/issues/5)) ([da868e2](https://github.com/ryankegerreis/nightcap/commit/da868e2e8b8b42bb7d97927a17f57a0f7225af72))
