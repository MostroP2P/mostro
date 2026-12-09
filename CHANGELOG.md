## Verifying the Release
In order to verify the release, you'll need to have gpg or gpg2 installed on your system. Once you've obtained a copy (and hopefully verified that as well), you'll first need to import the keys that have signed this release if you haven't done so already:
```bash
curl https://raw.githubusercontent.com/MostroP2P/mostro/main/keys/negrunch.asc | gpg --import
curl https://raw.githubusercontent.com/MostroP2P/mostro/main/keys/arkanoider.asc | gpg --import
curl https://raw.githubusercontent.com/MostroP2P/mostro/main/keys/catrya.asc | gpg --import
```
Once you have the required PGP keys, you can verify the release (assuming manifest.txt.sig.negrunch, manifest.txt.sig.arkanoider, manifest.txt.sig.catrya and manifest.txt are in the current directory) with:
```bash
gpg --verify manifest.txt.sig.negrunch manifest.txt
gpg --verify manifest.txt.sig.arkanoider manifest.txt
gpg --verify manifest.txt.sig.catrya manifest.txt

gpg: Signature made fri 10 oct 2025 11:28:03 -03
gpg:                using RSA key 1E41631D137BA2ADE55344F73852B843679AD6F0
gpg: Good signature from "Francisco Calderón <fjcalderon@gmail.com>" [ultimate]

gpg: Signature made fri 10 oct 2025 11:28:03 -03
gpg:                using RSA key 2E986CA1C5E7EA1635CD059C4989CC7415A43AEC
gpg: Good signature from "Arkanoider <github.913zc@simplelogin.com>" [ultimate]

gpg: Signature made fri 10 oct 2025 11:28:03 -03
gpg:                using RSA key 9A718444050F091D3D24CF6CE15E232F243D73E6
gpg: Good signature from "Catrya (github) <140891948+Catrya@users.noreply.github.com>" [ultimate]

```
That will verify the signature of the manifest file, which ensures integrity and authenticity of the archive you've downloaded locally containing the binaries. Next, depending on your operating system, you should then re-compute the sha256 hash of the archive with `shasum -a 256 <filename>`, compare it with the corresponding one in the manifest file, and ensure they match exactly.


## What's Changed in 0.20.4

### 🐛 Bug Fixes


* fix: log why a payout failed by [@grunch](https://github.com/grunch) in [#1113](https://github.com/MostroP2P/mostro/pull/1113)
* fix(cashu): gate order entry until lifecycle lands by [@Forte11Cuba](https://github.com/Forte11Cuba) in [#1111](https://github.com/MostroP2P/mostro/pull/1111)
* fix: report restore failures at once, cap at 60 s by [@Matobi98](https://github.com/Matobi98) in [#1142](https://github.com/MostroP2P/mostro/pull/1142)
* fix(yadio): canonicalise currency codes to uppercase by [@Arowolokehinde](https://github.com/Arowolokehinde) in [#896](https://github.com/MostroP2P/mostro/pull/896)
* fix(admin-settle): preserve post-settle processing (#1017) by [@ToRyVand](https://github.com/ToRyVand) in [#961](https://github.com/MostroP2P/mostro/pull/961)
* fix(rate): publish the rating event under the rated user's trade key by [@Catrya](https://github.com/Catrya) in [#1144](https://github.com/MostroP2P/mostro/pull/1144)
* fix: serialize add-invoice with the waiting-state timeout job by [@arkanoider](https://github.com/arkanoider) in [#1143](https://github.com/MostroP2P/mostro/pull/1143)
* fix(bond): keep a slash that could not settle and retry it by [@Catrya](https://github.com/Catrya) in [#1108](https://github.com/MostroP2P/mostro/pull/1108)
* fix(reputation): refuse import-reputation for banned accounts by [@Matobi98](https://github.com/Matobi98) in [#1128](https://github.com/MostroP2P/mostro/pull/1128)
* fix(cashu): one proof backs one escrow, whatever string carries it by [@Matobi98](https://github.com/Matobi98) in [#1131](https://github.com/MostroP2P/mostro/pull/1131)
* fix(take): reject takes from the maker's own identity by [@Catrya](https://github.com/Catrya) in [#1106](https://github.com/MostroP2P/mostro/pull/1106)
* fix: prune the replay guard lazily instead of scanning it per event by [@arkanoider](https://github.com/arkanoider) in [#1132](https://github.com/MostroP2P/mostro/pull/1132)
* fix: publish in-progress at every take of an order by [@grunch](https://github.com/grunch) in [#1130](https://github.com/MostroP2P/mostro/pull/1130)

### 💼 Other


* Fix/lnurl body cap by [@Matobi98](https://github.com/Matobi98) in [#1118](https://github.com/MostroP2P/mostro/pull/1118)

### 📚 Documentation


* docs(config): describe hold_invoice_expiration_window and expiration_seconds as what they enforce by [@Catrya](https://github.com/Catrya) in [#1151](https://github.com/MostroP2P/mostro/pull/1151)

### ⚙️ Miscellaneous Tasks


* ci: run the Rust checks on pull requests by [@Catrya](https://github.com/Catrya) in [#1150](https://github.com/MostroP2P/mostro/pull/1150)
* ci(ortsom): run the range-order family in the e2e gate by [@grunch](https://github.com/grunch) in [#1135](https://github.com/MostroP2P/mostro/pull/1135)

## Contributors
* [@grunch](https://github.com/grunch) made their contribution in [#1113](https://github.com/MostroP2P/mostro/pull/1113)
* [@Forte11Cuba](https://github.com/Forte11Cuba) made their contribution in [#1111](https://github.com/MostroP2P/mostro/pull/1111)
* [@Matobi98](https://github.com/Matobi98) made their contribution in [#1142](https://github.com/MostroP2P/mostro/pull/1142)
* [@Arowolokehinde](https://github.com/Arowolokehinde) made their contribution in [#896](https://github.com/MostroP2P/mostro/pull/896)
* [@Catrya](https://github.com/Catrya) made their contribution in [#1150](https://github.com/MostroP2P/mostro/pull/1150)
* [@ToRyVand](https://github.com/ToRyVand) made their contribution in [#961](https://github.com/MostroP2P/mostro/pull/961)
* [@arkanoider](https://github.com/arkanoider) made their contribution in [#1143](https://github.com/MostroP2P/mostro/pull/1143)

**Full Changelog**: https://github.com/MostroP2P/mostro/compare/v0.20.3...0.20.4

<!-- generated by git-cliff -->
