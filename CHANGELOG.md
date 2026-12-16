# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.13](https://github.com/Quantinuum/qir-qis/compare/v0.1.12...v0.1.13) (2026-12-16)


### Bug Fixes

* **ci:** preserve Release Please notes when uploading wheels ([#225](https://github.com/Quantinuum/qir-qis/issues/225)) ([038d4da](https://github.com/Quantinuum/qir-qis/commit/038d4da4001152a153f3eeb33d4ccb5e3276b4a9))
* **deps:** make rstest a dev dependency ([#223](https://github.com/Quantinuum/qir-qis/issues/223)) ([7634057](https://github.com/Quantinuum/qir-qis/commit/7634057a6929f00f61e789232c1da16729be7582))
* keep adjacent static result pairs in SSA ([#226](https://github.com/Quantinuum/qir-qis/issues/226)) ([db67f6c](https://github.com/Quantinuum/qir-qis/commit/db67f6c6d7861548b95196541c9d675f5e394056))

## [0.1.12](https://github.com/Quantinuum/qir-qis/compare/v0.1.11...v0.1.12) (2026-12-16)


### Bug Fixes

* **ci:** restore Linux wheel builds with `cibuildwheel` 4.4 ([#222](https://github.com/Quantinuum/qir-qis/issues/222)) ([b3c26ce](https://github.com/Quantinuum/qir-qis/commit/b3c26ce50e6aa495ce22478c76dac4b36fe9a2ff))
* **deps:** refresh Python tooling and migrate to Selene 0.3 ([#177](https://github.com/Quantinuum/qir-qis/issues/177)) ([3ef777c](https://github.com/Quantinuum/qir-qis/commit/3ef777c432c6fd052ae79e3299379ac1bbcf5f90))
* **deps:** update serde_json to resolve audit vulnerabilities ([#217](https://github.com/Quantinuum/qir-qis/issues/217)) ([5080fc7](https://github.com/Quantinuum/qir-qis/commit/5080fc7ad9cc54f7943769ccf8ef96bc2b9ca34a))
* handle empty output tags and preserve record schemas ([#202](https://github.com/Quantinuum/qir-qis/issues/202)) ([29a1e51](https://github.com/Quantinuum/qir-qis/commit/29a1e517962861b8ce4d700bb71714564946401c))
* make static result lowering control-flow safe ([#203](https://github.com/Quantinuum/qir-qis/issues/203)) ([4533cd6](https://github.com/Quantinuum/qir-qis/commit/4533cd69bfc2e31b3d31b3906bcabdc8eb6e7d1e))
* preserve explicit result labels on fallback collisions ([#199](https://github.com/Quantinuum/qir-qis/issues/199)) ([39f5067](https://github.com/Quantinuum/qir-qis/commit/39f50672f22fe5e690e5d72f65583c698c5e2e24))
* reject recursive QIR call cycles before lowering ([#201](https://github.com/Quantinuum/qir-qis/issues/201)) ([deec4b7](https://github.com/Quantinuum/qir-qis/commit/deec4b74df0bf5bbc17e182e8940fc6f63612e4f))
* reject unsupported computed static qubit handles ([#200](https://github.com/Quantinuum/qir-qis/issues/200)) ([941c19e](https://github.com/Quantinuum/qir-qis/commit/941c19ea4798e3363135055d3b6df02b91068c8a))
* support array-loaded static result IDs in entry-only programs ([#219](https://github.com/Quantinuum/qir-qis/issues/219)) ([a46587b](https://github.com/Quantinuum/qir-qis/commit/a46587b2a71e7ba9a6dc1d4f5170ea78b9825edf))
* support static result arrays and dynamic result lifetimes ([#189](https://github.com/Quantinuum/qir-qis/issues/189)) ([d4ee1a6](https://github.com/Quantinuum/qir-qis/commit/d4ee1a6a202db68c2945f328f5e7710068cde03f))
* **validation:** reject QIR barrier arity mismatches ([#218](https://github.com/Quantinuum/qir-qis/issues/218)) ([f1fe84c](https://github.com/Quantinuum/qir-qis/commit/f1fe84c364171c457b689bfb3cfc98462f8e8201))


### Performance Improvements

* **validation:** avoid direct operand position allocations ([#164](https://github.com/Quantinuum/qir-qis/issues/164)) ([256bc7f](https://github.com/Quantinuum/qir-qis/commit/256bc7f337c326a940253acf3504a437ab54725c))

## [0.1.11](https://github.com/Quantinuum/qir-qis/compare/v0.1.10...v0.1.11) (2026-09-01)


### Bug Fixes

* **convert:** improve error message for missing required_num_qubits attribute ([#150](https://github.com/Quantinuum/qir-qis/issues/150)) ([0444c75](https://github.com/Quantinuum/qir-qis/commit/0444c75e4872ebccdffc3d061427b2b8ee24ab18))
* **deps:** bump inkwell to 0.10.0 and correct bitcode buffer sizing ([#137](https://github.com/Quantinuum/qir-qis/issues/137)) ([7f40f98](https://github.com/Quantinuum/qir-qis/commit/7f40f982ea163688bc18b1556621ba701b6fb069))
* **deps:** bump log from 0.4.33 to 0.4.34 ([#148](https://github.com/Quantinuum/qir-qis/issues/148)) ([910543a](https://github.com/Quantinuum/qir-qis/commit/910543a2cf5b336c9d08832ac6c553aee8623876))
* **deps:** bump the wasm group with 2 updates ([#147](https://github.com/Quantinuum/qir-qis/issues/147)) ([3becb4c](https://github.com/Quantinuum/qir-qis/commit/3becb4c0e8bdf3f8e27e8fcb2c64785b436aafcb))
* **deps:** bump wasm-encoder from 0.256.0 to 0.257.1 in /fuzz in the wasm group ([#149](https://github.com/Quantinuum/qir-qis/issues/149)) ([444b44b](https://github.com/Quantinuum/qir-qis/commit/444b44be39cb20220e9b70d1b37d80494515f8cf))
* **deps:** update wasm cohort and fuzz CI ([#141](https://github.com/Quantinuum/qir-qis/issues/141)) ([cf03ff3](https://github.com/Quantinuum/qir-qis/commit/cf03ff37f4f0a6e8265a0bb58efa10368e0190e9))
* **validation:** harden static resource handling ([#152](https://github.com/Quantinuum/qir-qis/issues/152)) ([3ec0924](https://github.com/Quantinuum/qir-qis/commit/3ec092432cb5051d783deeb96cde021b19f7b242))
* **validation:** make `validate_qir_call_sites` mutation-resistant ([#134](https://github.com/Quantinuum/qir-qis/issues/134)) ([edd9620](https://github.com/Quantinuum/qir-qis/commit/edd962031b87a0d4840d5b99992d26611b659cb3))


### Performance Improvements

* avoid string allocations in label extraction ([#144](https://github.com/Quantinuum/qir-qis/issues/144)) ([65acc65](https://github.com/Quantinuum/qir-qis/commit/65acc65bc171e61b16251a1230d7aec093bb8b08))
* replace linear search array with phf::Set for reserved passthrough names ([#145](https://github.com/Quantinuum/qir-qis/issues/145)) ([fba93b3](https://github.com/Quantinuum/qir-qis/commit/fba93b335f729f280eed31ed517bf64b3928cec8))
* **validation:** consolidate validate_qir call-site traversals ([#130](https://github.com/Quantinuum/qir-qis/issues/130)) ([e8d8bb0](https://github.com/Quantinuum/qir-qis/commit/e8d8bb05c17f950ccba9f7b69a008a1a1e5624d3))

## [0.1.10](https://github.com/Quantinuum/qir-qis/compare/v0.1.9...v0.1.10) (2026-07-02)


### Bug Fixes

* consolidate repeated validate_qir module flag errors ([#120](https://github.com/Quantinuum/qir-qis/issues/120)) ([f481928](https://github.com/Quantinuum/qir-qis/commit/f48192877b3b6952530f772271c2af96afa9a8f2))
* **windows:** restore optimized llvm21 conversion coverage ([#121](https://github.com/Quantinuum/qir-qis/issues/121)) ([eb9dbd4](https://github.com/Quantinuum/qir-qis/commit/eb9dbd4fc9fa5e07849466c68db852a025ee0a4c))

## [0.1.9](https://github.com/Quantinuum/qir-qis/compare/v0.1.8...v0.1.9) (2026-06-29)


### Features

* **api:** add external call passthrough hook ([#116](https://github.com/Quantinuum/qir-qis/issues/116)) ([2aa742d](https://github.com/Quantinuum/qir-qis/commit/2aa742d70ce099d5fce43e386b9245b56df82512))


### Bug Fixes

* avoid panic on malformed dynamic array RT calls ([#109](https://github.com/Quantinuum/qir-qis/issues/109)) ([8da6284](https://github.com/Quantinuum/qir-qis/commit/8da628421c80772d388dbafac132986af9798891))
* avoid panic on malformed module flag names ([#107](https://github.com/Quantinuum/qir-qis/issues/107)) ([1219fc1](https://github.com/Quantinuum/qir-qis/commit/1219fc11f77a1c82c5e08f8c830ef7b669960f1b))
* **ci:** pin release hugrenv action and trim workflow permissions ([#108](https://github.com/Quantinuum/qir-qis/issues/108)) ([fc06374](https://github.com/Quantinuum/qir-qis/commit/fc063740b4a64b73cedf812b3613d06f7eef80b0))
* eliminate code scanning false positives ([#98](https://github.com/Quantinuum/qir-qis/issues/98)) ([4fdfaae](https://github.com/Quantinuum/qir-qis/commit/4fdfaae15886d6537bf2ea1c391feb4d77a9e824))
* reduce workflow token permissions ([#110](https://github.com/Quantinuum/qir-qis/issues/110)) ([57a7924](https://github.com/Quantinuum/qir-qis/commit/57a7924c1bf2d412db3971a9f44b01ee1e949e20))
* reject raw ___barrier QTM declarations during validation ([#106](https://github.com/Quantinuum/qir-qis/issues/106)) ([d546577](https://github.com/Quantinuum/qir-qis/commit/d546577cf28fb4c9aad1cb856148ad5fd767da9c))
* static qubit index bounds check during QIR lowering ([#104](https://github.com/Quantinuum/qir-qis/issues/104)) ([beaf49a](https://github.com/Quantinuum/qir-qis/commit/beaf49a341cb596a6502a65cd0a15b4c004b80c0))

## [0.1.8](https://github.com/Quantinuum/qir-qis/compare/v0.1.7...v0.1.8) (2026-05-04)


### Bug Fixes

* expose bitcode helpers and update QIR 2 fixtures ([#81](https://github.com/Quantinuum/qir-qis/issues/81)) ([ef3f7c2](https://github.com/Quantinuum/qir-qis/commit/ef3f7c2dd4e5625aa08dccf3678c6c5f17ce3c05))

## [0.1.7](https://github.com/Quantinuum/qir-qis/compare/v0.1.6...v0.1.7) (2026-04-29)


### Features

* support dynamic allocation and arrays ([#48](https://github.com/Quantinuum/qir-qis/issues/48)) ([2876149](https://github.com/Quantinuum/qir-qis/commit/287614919847c144b27d938f0bfea9bf2c5b49a6))

## [0.1.6](https://github.com/Quantinuum/qir-qis/compare/v0.1.5...v0.1.6) (2026-04-22)


### Features

* **ci:** expand supported Linux and macOS wheel targets ([#73](https://github.com/Quantinuum/qir-qis/issues/73)) ([bcfb88c](https://github.com/Quantinuum/qir-qis/commit/bcfb88cf663310c1bc7933d1ee86caa1c0867b83))

## [0.1.5](https://github.com/Quantinuum/qir-qis/compare/v0.1.4...v0.1.5) (2026-04-21)


### Features

* add mz leaked support ([#70](https://github.com/Quantinuum/qir-qis/issues/70)) ([c9116a1](https://github.com/Quantinuum/qir-qis/commit/c9116a1fe07a6a9558a7abcb31b3a8edafe9d24e))


### Bug Fixes

* add robustness coverage and cross-platform guardrails ([#59](https://github.com/Quantinuum/qir-qis/issues/59)) ([72ccb62](https://github.com/Quantinuum/qir-qis/commit/72ccb62f430f4a6ea49db195a2f76130947f7f16))
* add Windows guardrails for optimized conversion ([#51](https://github.com/Quantinuum/qir-qis/issues/51)) ([0ac66a1](https://github.com/Quantinuum/qir-qis/commit/0ac66a189ea3e905713a0789ea2058e0e6021e63))
* read module flags from named metadata ([#47](https://github.com/Quantinuum/qir-qis/issues/47)) ([4db37b5](https://github.com/Quantinuum/qir-qis/commit/4db37b5777147432bc591b0f7b9586a361c1c898))
* restore selene-compatible public bitcode bytes ([#72](https://github.com/Quantinuum/qir-qis/issues/72)) ([ad27b4e](https://github.com/Quantinuum/qir-qis/commit/ad27b4e3fe4de0958f59e68302cae28e466d7df8))
* support inkwell 0.9 upgrade ([#69](https://github.com/Quantinuum/qir-qis/issues/69)) ([3d13edd](https://github.com/Quantinuum/qir-qis/commit/3d13edd89ffd4c4c6a6c65f883a05d6ae3cc4ac2))

## [0.1.4](https://github.com/Quantinuum/qir-qis/compare/v0.1.3...v0.1.4) (2026-03-17)


### Features

* support QIR 2.0 conversion with LLVM 21 ([#34](https://github.com/Quantinuum/qir-qis/issues/34)) ([5d71a0e](https://github.com/Quantinuum/qir-qis/commit/5d71a0ed1b60b69e8bd365fd32134ad48ab53375))


### Bug Fixes

* preserve entry metadata without Windows CI crashes ([#38](https://github.com/Quantinuum/qir-qis/issues/38)) ([41a275e](https://github.com/Quantinuum/qir-qis/commit/41a275edb59a0c5ac3270830bd884f0d28fd92d2))

## [0.1.3](https://github.com/Quantinuum/qir-qis/compare/v0.1.2...v0.1.3) (2026-02-24)


### Features

* add support for barrier instructions ([#27](https://github.com/Quantinuum/qir-qis/issues/27)) ([95d5ec2](https://github.com/Quantinuum/qir-qis/commit/95d5ec267c163a646e090bf9565af29714222df7))

## [0.1.2](https://github.com/Quantinuum/qir-qis/compare/v0.1.1...v0.1.2) (2026-02-04)


### Bug Fixes

* **rust API:** update deps ([#20](https://github.com/Quantinuum/qir-qis/issues/20)) ([c74f764](https://github.com/Quantinuum/qir-qis/commit/c74f764fd20c6b729ff08f3cdd01f1e3be84c240)), closes [#18](https://github.com/Quantinuum/qir-qis/issues/18)

## [0.1.1](https://github.com/Quantinuum/qir-qis/compare/v0.1.0...v0.1.1) (2026-01-23)


### Bug Fixes

* remove `_core` from Rust API ([#14](https://github.com/Quantinuum/qir-qis/issues/14)) ([c9f3b16](https://github.com/Quantinuum/qir-qis/commit/c9f3b160f052539e169523625ce89f5d090fb1e3))

## [0.1.0] - 2026-01-22

### Added

* Initial release of QIR-QIS compiler
* QIR validation for LLVM bitcode
* Translation from QIR to Quantinuum QIS instruction set
* Configurable LLVM optimization levels (0-3)
* Support for multiple target architectures (aarch64, x86-64, native)
* Command-line interface for QIR compilation
* Python bindings with full API:
  * `qir_ll_to_bc()` - Convert LLVM IR text to bitcode
  * `validate_qir()` - Validate QIR bitcode
  * `qir_to_qis()` - Compile QIR to QIS
  * `get_entry_attributes()` - Extract entry point metadata
* Rust library API for embedding in other projects
* Python package distribution via PyPI
* Rust crate distribution via crates.io
* Comprehensive test suite with snapshot testing
* Integration with Selene quantum simulator for testing
* CI/CD pipeline with GitHub Actions
* Documentation and examples

[0.1.0]: https://github.com/quantinuum/qir-qis/releases/tag/v0.1.0
<!-- markdownlint-disable-file MD012 -->
