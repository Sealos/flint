# Changelog

## [0.14.0](https://github.com/Sealos/flint/compare/v0.13.0...v0.14.0) (2026-12-25)


### Features

* **app:** copy a forward's address, keep a stopped row and reach live sessions ([#1540](https://github.com/Sealos/flint/issues/1540)) ([82421d9](https://github.com/Sealos/flint/commit/82421d955ccc1b4e2f7beaf1ba8b03382786d432))
* **app:** count Helm drift across a set and open a release from its cell ([#1530](https://github.com/Sealos/flint/issues/1530)) ([5c31e53](https://github.com/Sealos/flint/commit/5c31e53c185cf4a2bde9bb0a3fdff9ee03d828d0))
* **app:** follow an External Secrets refresh to its result ([#1545](https://github.com/Sealos/flint/issues/1545)) ([2f3dd81](https://github.com/Sealos/flint/commit/2f3dd815ca4bef531799ba12f29749f8a7d7d7af))
* **app:** keep the detail pane's evidence current and link related objects ([#1554](https://github.com/Sealos/flint/issues/1554)) ([bfddcb3](https://github.com/Sealos/flint/commit/bfddcb3b9880b4abac2380a5814fd92f10f8b50f))
* **app:** list every port forward in one panel and announce a failure ([#1537](https://github.com/Sealos/flint/issues/1537)) ([c1b8d8e](https://github.com/Sealos/flint/commit/c1b8d8e6557ab9d6a3382384a7a9675912ae49e3))
* **app:** name the clusters a list could not read in full ([#1534](https://github.com/Sealos/flint/issues/1534)) ([0731c2e](https://github.com/Sealos/flint/commit/0731c2ee11c1098b3f44bc5eb01560f776e08dab))
* **app:** never go on in a log or shell tab as if nothing changed ([#1548](https://github.com/Sealos/flint/issues/1548)) ([7e7c29e](https://github.com/Sealos/flint/commit/7e7c29ee921f2ce078916da77dc50b200635633b))
* **app:** open the lists behind External Secrets counts ([#1557](https://github.com/Sealos/flint/issues/1557)) ([deae0c2](https://github.com/Sealos/flint/commit/deae0c21fb8f4d7a2f770a037028164581db22fc))
* **app:** retry members in a set and count what is held ([#1515](https://github.com/Sealos/flint/issues/1515)) ([c48bd10](https://github.com/Sealos/flint/commit/c48bd109e0a7437218d8e5cd02ebfc1ed36cb2d7))
* **app:** run a fleet action on one cluster first and report only what is known ([#1551](https://github.com/Sealos/flint/issues/1551)) ([dac46a6](https://github.com/Sealos/flint/commit/dac46a6728335978d397dfeaa81416d754689050))
* **app:** say how long and how full on the cluster Overview ([#1543](https://github.com/Sealos/flint/issues/1543)) ([9180ae4](https://github.com/Sealos/flint/commit/9180ae4a67eb25ab50da72da36aca27ee40e6ffe))
* **app:** say what a comparison covers, mark what differs and copy it ([#1541](https://github.com/Sealos/flint/issues/1541)) ([201b7ba](https://github.com/Sealos/flint/commit/201b7ba732460ffd00f5187c7260e313760a43ee))
* **app:** say what is paused, held or failing, and why ([#1552](https://github.com/Sealos/flint/issues/1552)) ([1820cd3](https://github.com/Sealos/flint/commit/1820cd3fe1c8f4f5e28d9c6c1dc5d799381d0f2c))
* **app:** say what the yaml check checked ([#1523](https://github.com/Sealos/flint/issues/1523)) ([93a736e](https://github.com/Sealos/flint/commit/93a736e2ba6972dcf577417b1f6564c1c8084d80))
* **app:** say why a connection failed and what it waits for ([#1542](https://github.com/Sealos/flint/issues/1542)) ([fe64979](https://github.com/Sealos/flint/commit/fe6497930d6b27676cf40505299934cdaa88a444))
* **app:** say why a recording is paused, and keep its screen true to what was read ([#1544](https://github.com/Sealos/flint/issues/1544)) ([5583189](https://github.com/Sealos/flint/commit/558318967c9bf8b280c5cd076127b1741f9918d2))
* **app:** show a whole paste before it runs and say how a shell ended ([#1535](https://github.com/Sealos/flint/issues/1535)) ([0ba4d7b](https://github.com/Sealos/flint/commit/0ba4d7be1af8583daa8db28b69a350240ed18b24))
* **core:** ask before an edited kubeconfig runs a sign-in program ([#1564](https://github.com/Sealos/flint/issues/1564)) ([a7617d9](https://github.com/Sealos/flint/commit/a7617d902dd9cd57c23212f6a395d56053eee805))
* **core:** export a recording's time range ([#1511](https://github.com/Sealos/flint/issues/1511)) ([04771b3](https://github.com/Sealos/flint/commit/04771b3a7007ab8862017541cbcf7322ea3ba335))
* **core:** read a folder of kubeconfig files ([#1549](https://github.com/Sealos/flint/issues/1549)) ([d842a3a](https://github.com/Sealos/flint/commit/d842a3af28b3394e3db691d4a5cdcc6a23334336))
* **fleet:** choose which clusters a Restart or Scale changes ([#1478](https://github.com/Sealos/flint/issues/1478)) ([5e3ef36](https://github.com/Sealos/flint/commit/5e3ef368da11e9b572e98fed220a5155ff51dbb8))
* **fleet:** connect watched clusters for a Restart or Scale from Home ([#1484](https://github.com/Sealos/flint/issues/1484)) ([a192f08](https://github.com/Sealos/flint/commit/a192f08b269f00b69918db3466e7f058933016f3))
* **helm:** find and copy in the Helm manifest and values ([#1480](https://github.com/Sealos/flint/issues/1480)) ([6ba000e](https://github.com/Sealos/flint/commit/6ba000e737e880b4bc91e2eb4f57e95078063c5e))
* **logs:** say what a log tab does not read, show or save ([#1532](https://github.com/Sealos/flint/issues/1532)) ([8f172f9](https://github.com/Sealos/flint/commit/8f172f9b7f7395eebb12483106257779d260769c))
* **terminal:** choose the command when opening a container shell ([#1495](https://github.com/Sealos/flint/issues/1495)) ([18e4da1](https://github.com/Sealos/flint/commit/18e4da1929816b470b7d3a22dd76b398ba0daa0c)), refs [#1168](https://github.com/Sealos/flint/issues/1168)


### Bug Fixes

* **alerts:** say which clusters alert, what is open and what gets acknowledged ([#1529](https://github.com/Sealos/flint/issues/1529)) ([afb9587](https://github.com/Sealos/flint/commit/afb95875e37bc133b2cc021f3ed86ebc9194da2e)), refs [#1395](https://github.com/Sealos/flint/issues/1395) [#1400](https://github.com/Sealos/flint/issues/1400) [#1401](https://github.com/Sealos/flint/issues/1401) [#1403](https://github.com/Sealos/flint/issues/1403)
* **app:** disclose snoozes and identify dashboard targets by cluster ([#1489](https://github.com/Sealos/flint/issues/1489)) ([493544b](https://github.com/Sealos/flint/commit/493544bd2a0943f79b44a9ac3dfe206c33eafbc3))
* **app:** do not overstate free capacity or present partial namespace usage as complete ([#1522](https://github.com/Sealos/flint/issues/1522)) ([7c7cc95](https://github.com/Sealos/flint/commit/7c7cc9546e113f3c890b8a478324af5db5e568ae))
* **app:** hold the paste question to the rule for held and early keys ([#1547](https://github.com/Sealos/flint/issues/1547)) ([f7c4c64](https://github.com/Sealos/flint/commit/f7c4c6416b088d9cc26754517e390274fbfe2d0d))
* **app:** keep every default list column in view at 1280 px ([#1513](https://github.com/Sealos/flint/issues/1513)) ([d16cb1d](https://github.com/Sealos/flint/commit/d16cb1d1950ed379d4e17f41026da0655c64b30b))
* **app:** keep External Secrets counts honest and its refreshes in reach ([#1533](https://github.com/Sealos/flint/issues/1533)) ([85ce02f](https://github.com/Sealos/flint/commit/85ce02f14414f9d1a76934c21d4d5f42973428a9))
* **app:** keep the cluster's name in the header and show a finished pod as finished ([#1555](https://github.com/Sealos/flint/issues/1555)) ([bbc616e](https://github.com/Sealos/flint/commit/bbc616eb1a344698cfbefb26df5eae59f109c0a6))
* **app:** keep the Helm pane in place, name its revision and lead on from a failed read ([#1538](https://github.com/Sealos/flint/issues/1538)) ([e315741](https://github.com/Sealos/flint/commit/e315741bace04cbb94bab6f91e7b07828f72f086))
* **app:** make External Secrets and condition colours tell the truth ([#1527](https://github.com/Sealos/flint/issues/1527)) ([969a418](https://github.com/Sealos/flint/commit/969a418421e140878797965bffe60ef47f860610))
* **app:** make interface wording consistent ([#1501](https://github.com/Sealos/flint/issues/1501)) ([3a655db](https://github.com/Sealos/flint/commit/3a655dbcf2ba5730555760a6b04b8866342ab877)), refs [#1225](https://github.com/Sealos/flint/issues/1225)
* **app:** never act on an object another view covers ([#1520](https://github.com/Sealos/flint/issues/1520)) ([21373ab](https://github.com/Sealos/flint/commit/21373abf678cdb65a46ac160b8f261a28b93309e))
* **app:** open scaler problem rows by group and hide old ReplicaSet revisions in set lists ([#1476](https://github.com/Sealos/flint/issues/1476)) ([1601b4e](https://github.com/Sealos/flint/commit/1601b4ee67ae164c6dbff4c548177114186f84bb))
* **app:** preserve alert selections and clarify cluster connections and imports ([#1485](https://github.com/Sealos/flint/issues/1485)) ([c536f10](https://github.com/Sealos/flint/commit/c536f10c77210dbcf7b3a15be9bb3901187d0089))
* **app:** say when watching stops without anyone choosing it ([#1514](https://github.com/Sealos/flint/issues/1514)) ([06ca9c2](https://github.com/Sealos/flint/commit/06ca9c2da7b5021aa874b73bf34964771eb253e2)), refs [#1396](https://github.com/Sealos/flint/issues/1396) [#1397](https://github.com/Sealos/flint/issues/1397) [#1398](https://github.com/Sealos/flint/issues/1398) [#1402](https://github.com/Sealos/flint/issues/1402)
* **app:** show current usage on the Overview's capacity cards again ([#1553](https://github.com/Sealos/flint/issues/1553)) ([9852fb7](https://github.com/Sealos/flint/commit/9852fb77324441c618cfea7ac5e701b9b89707e1))
* **app:** show failed Helm releases first and in full, and never swap the selected one ([#1512](https://github.com/Sealos/flint/issues/1512)) ([bee4d52](https://github.com/Sealos/flint/commit/bee4d52750126c8ba8d189e60bb17a67158e2161)), refs [#1426](https://github.com/Sealos/flint/issues/1426)
* **app:** show how old and complete a comparison is, and read its values in full ([#1526](https://github.com/Sealos/flint/issues/1526)) ([2bc601c](https://github.com/Sealos/flint/commit/2bc601cdea31e1fb741ed98895561d19f2545939)), refs [#1420](https://github.com/Sealos/flint/issues/1420) [#1421](https://github.com/Sealos/flint/issues/1421)
* **app:** show problems on collapsed cluster dots and state on nav rows ([#1474](https://github.com/Sealos/flint/issues/1474)) ([e90db57](https://github.com/Sealos/flint/commit/e90db57b59bbdf305bd4cee09f0c4d426cb0496c))
* **app:** show starting and unreadable clusters honestly in the sidebar and on Home ([#1481](https://github.com/Sealos/flint/issues/1481)) ([bd6ed23](https://github.com/Sealos/flint/commit/bd6ed2382dbf27a68701d5f0d7e1c50577aa8bf1))
* **app:** show suppressed, unchecked and cut-off problems ([#1510](https://github.com/Sealos/flint/issues/1510)) ([0c372ae](https://github.com/Sealos/flint/commit/0c372ae48caa42ab412a313f168122958d10352c))
* **app:** state the real watch and health state in the sidebar, menus and set bar ([#1528](https://github.com/Sealos/flint/issues/1528)) ([0c2e154](https://github.com/Sealos/flint/commit/0c2e154e888bab4fdc81d77f50a5060c676b1556)), refs [#1407](https://github.com/Sealos/flint/issues/1407) [#1408](https://github.com/Sealos/flint/issues/1408) [#1410](https://github.com/Sealos/flint/issues/1410) [#1411](https://github.com/Sealos/flint/issues/1411)
* **app:** stop cutting off and overlapping text in narrow and full views ([#1556](https://github.com/Sealos/flint/issues/1556)) ([a5a443b](https://github.com/Sealos/flint/commit/a5a443b7ab06e187b517d28514128c240c8d23d0))
* **core:** check a chosen shell command's pod again after the computer slept ([#1505](https://github.com/Sealos/flint/issues/1505)) ([6649a9a](https://github.com/Sealos/flint/commit/6649a9aa5dae21af636c398bf413d029d418feb9))
* **core:** count time asleep in the age of a Sign In click ([#1524](https://github.com/Sealos/flint/issues/1524)) ([9fac0f2](https://github.com/Sealos/flint/commit/9fac0f29f6574a6d5931ab77757b2ffedf3449d0))
* **core:** expire stale telemetry during retries and refresh pod request totals ([#1494](https://github.com/Sealos/flint/issues/1494)) ([0140fa3](https://github.com/Sealos/flint/commit/0140fa3f419ced91d8c42c03c78f643e79db3330))
* **core:** recover stalled lists and short watches, and count in-stream refusals ([#1492](https://github.com/Sealos/flint/issues/1492)) ([857cdb8](https://github.com/Sealos/flint/commit/857cdb85da15f11bf9e6ac5d6e1baf400f24ebe9))
* **core:** stop side polls and pod usage interest when nothing shows the data ([#1477](https://github.com/Sealos/flint/issues/1477)) ([ffa2f21](https://github.com/Sealos/flint/commit/ffa2f2193b6c9e6cf5756be073d3cd3596d132e3))
* **dock:** show the cluster's colour tag on tabs, shells and forwards ([#1521](https://github.com/Sealos/flint/issues/1521)) ([c2c6cab](https://github.com/Sealos/flint/commit/c2c6cab18507183f1a04dd66b6ba0c75818350aa))
* **fleet:** disconnect a cluster again once its last port-forward ends ([#1500](https://github.com/Sealos/flint/issues/1500)) ([85d1baf](https://github.com/Sealos/flint/commit/85d1baf43101a36db2ec4bc96cea36704b4815bd))
* **fleet:** give out no connection of a cluster left out of an action ([#1518](https://github.com/Sealos/flint/issues/1518)) ([c728d96](https://github.com/Sealos/flint/commit/c728d96bfd1bf36a35b7fd04b41b6e99492a5d9f))
* **fleet:** give out no connection of an action that has ended ([#1506](https://github.com/Sealos/flint/issues/1506)) ([2653ed9](https://github.com/Sealos/flint/commit/2653ed910ec991e7ba99bb1e70ae97ccbf7a7f88))
* **list:** fit the filter placeholder beside the detail pane ([#1483](https://github.com/Sealos/flint/issues/1483)) ([3cae2fd](https://github.com/Sealos/flint/commit/3cae2fda43877cda032460b17b3fbdd65a760441))
* **logs:** read severity from a line's level and let errors be shown alone ([#1517](https://github.com/Sealos/flint/issues/1517)) ([e549338](https://github.com/Sealos/flint/commit/e5493388f1f593af58781a5cad11c12e762b3093))
* make write confirmations and their results say what happens ([#1519](https://github.com/Sealos/flint/issues/1519)) ([84be17d](https://github.com/Sealos/flint/commit/84be17d9c998f14b2a9e060a443472b323d92ae6))
* **recordings:** say what a recording did not capture ([#1507](https://github.com/Sealos/flint/issues/1507)) ([2537fc1](https://github.com/Sealos/flint/commit/2537fc1b895316901744b116cf2d485b3a59053c)), refs [#1429](https://github.com/Sealos/flint/issues/1429) [#1430](https://github.com/Sealos/flint/issues/1430) [#1431](https://github.com/Sealos/flint/issues/1431) [#1197](https://github.com/Sealos/flint/issues/1197)
* **recordings:** show the lines leading up to a clicked event above its line ([#1496](https://github.com/Sealos/flint/issues/1496)) ([b0fa162](https://github.com/Sealos/flint/commit/b0fa16286ba066e26be06150bbc0e1042fa40153))
* **sync:** keep list freshness indicators aligned with rendered rows ([#1493](https://github.com/Sealos/flint/issues/1493)) ([1b3102b](https://github.com/Sealos/flint/commit/1b3102b62110c789174c880a47d0acbe8077f7bf))
* **sync:** preserve namespace coverage during polling and detail refresh ([#1491](https://github.com/Sealos/flint/issues/1491)) ([d85b79e](https://github.com/Sealos/flint/commit/d85b79e3ba3578b60a94a2baf9d866c586e59fca))
* **terminal:** say that closing a shell may leave its command running in the pod ([#1516](https://github.com/Sealos/flint/issues/1516)) ([b652e48](https://github.com/Sealos/flint/commit/b652e4825c3a4f810749984312f232ab0322a181))


### Performance

* **alerts:** judge alert passes off the UI thread ([#1499](https://github.com/Sealos/flint/issues/1499)) ([efc6383](https://github.com/Sealos/flint/commit/efc638348b0b58defea8ab174cc17fdc49085793))
* **app:** show the first window before the login shell answers ([#1508](https://github.com/Sealos/flint/issues/1508)) ([76915c9](https://github.com/Sealos/flint/commit/76915c91cdd8d913f9531946917e1304592b99bd))
* **app:** skip redraw work nobody sees ([#1497](https://github.com/Sealos/flint/issues/1497)) ([8defa41](https://github.com/Sealos/flint/commit/8defa416ba13415fa6ff812c50000a6c5d8f8164))
* **app:** stop the work a covered list and an unchanged menu bar cost ([#1550](https://github.com/Sealos/flint/issues/1550)) ([90eb4ae](https://github.com/Sealos/flint/commit/90eb4ae8c67fc8e9992f06bb6568cffd3e2dbc18))
* **core:** keep list snapshots sorted and read the last sample in constant time ([#1498](https://github.com/Sealos/flint/issues/1498)) ([d07fd5a](https://github.com/Sealos/flint/commit/d07fd5a0ea282310e48a6b514430d78cbaa5056b))
* **recordings:** cheaper timeline bounds, event markers and live refresh ([#1475](https://github.com/Sealos/flint/issues/1475)) ([acf159a](https://github.com/Sealos/flint/commit/acf159a200673133c43348a4efba1649f2fa6b9d))
* reuse Home lookups and list metrics and sample combined columns directly ([#1487](https://github.com/Sealos/flint/issues/1487)) ([c57c4ab](https://github.com/Sealos/flint/commit/c57c4ab4de6b8e49553307acc6b753fdcb5b83f3))
* **telemetry:** evaluate problems without holding the store lock ([#1488](https://github.com/Sealos/flint/issues/1488)) ([3db5a45](https://github.com/Sealos/flint/commit/3db5a45d11790a27aea383b8959be54f68a7a1a2))
* **telemetry:** wake views only for the clusters they show ([#1509](https://github.com/Sealos/flint/issues/1509)) ([3c304d4](https://github.com/Sealos/flint/commit/3c304d46bc48c24fda3669ad7286a881e1f2a8ad))

## [0.13.0](https://github.com/Sealos/flint/compare/v0.12.1...v0.13.0) (2026-12-19)


### Features

* **alerts:** incident history with 30-day retention, recurrence, filters, timeline and handover export ([#1387](https://github.com/Sealos/flint/issues/1387)) ([e51b19a](https://github.com/Sealos/flint/commit/e51b19aa85fa87d70e879e8bd84220961d0f4b53))
* **alerts:** open the alerts inbox from Show Alerts and bind Cmd-Shift-A ([#1363](https://github.com/Sealos/flint/issues/1363)) ([ddb97a7](https://github.com/Sealos/flint/commit/ddb97a71c29af850535e4ea2d65efd01c575da01))
* **alerts:** raise an alert when a kept-watching cluster loses coverage ([#1379](https://github.com/Sealos/flint/issues/1379)) ([9d0982b](https://github.com/Sealos/flint/commit/9d0982b8fdd5634e9085acd244c9b42c7600b468))
* **alerts:** send alerts to a webhook, off by default, with Slack and ntfy presets ([#1369](https://github.com/Sealos/flint/issues/1369)) ([7717161](https://github.com/Sealos/flint/commit/7717161c7b6f7e7d9a99ad638479c82d7d7edbc3))
* **alerts:** show open alerts in a sidebar view with filters and row actions ([#1383](https://github.com/Sealos/flint/issues/1383)) ([6cde1cb](https://github.com/Sealos/flint/commit/6cde1cb2d9045834b306238279a6c0d9e5b2e669))
* **app:** a warmer, quieter theme with one accent and text-only status ([#1360](https://github.com/Sealos/flint/issues/1360)) ([37959a4](https://github.com/Sealos/flint/commit/37959a49108da4ca338cbacde1c2f7cc67731ad3))
* **app:** ask for a second press before the quit shortcut quits ([#1386](https://github.com/Sealos/flint/issues/1386)) ([287616d](https://github.com/Sealos/flint/commit/287616db692a7875fd692d767ca4cd25252712fc))
* **app:** show a menu bar or tray item while clusters are kept watching ([#1366](https://github.com/Sealos/flint/issues/1366)) ([6ecacb9](https://github.com/Sealos/flint/commit/6ecacb9f428005d0608e3c85373f13127f1773f8))
* **helm:** link resources and problems to their Helm release ([#1361](https://github.com/Sealos/flint/issues/1361)) ([98c6814](https://github.com/Sealos/flint/commit/98c68140303fedbeeffb2af788c36dd10d9af4f0))
* **history:** keep a local log of every write and fleet run ([#1390](https://github.com/Sealos/flint/issues/1390)) ([539207f](https://github.com/Sealos/flint/commit/539207f8aada1ccbcca2ef0705f8d03f8307ce1a))
* **home:** compact table mode, folded healthy clusters and Home filters ([#1365](https://github.com/Sealos/flint/issues/1365)) ([a54836d](https://github.com/Sealos/flint/commit/a54836db7bd853de52897d18272f1f9a301f006f))
* **home:** group a workload failing on several clusters into one expandable problem row ([#1380](https://github.com/Sealos/flint/issues/1380)) ([6da3ea1](https://github.com/Sealos/flint/commit/6da3ea1fbadff2fea98c579ad89228ddc129fb7e))
* **home:** lead the summary with problem counts, then coverage ([#1324](https://github.com/Sealos/flint/issues/1324)) ([93b5e6a](https://github.com/Sealos/flint/commit/93b5e6a1ff3916263f30102c8459e6b5b5c921dd))
* **home:** make the summary counts show what they count ([#1391](https://github.com/Sealos/flint/issues/1391)) ([95c6382](https://github.com/Sealos/flint/commit/95c6382f832e0073f4ec72c42c2597aeecc2c370))
* **home:** open the cluster's filtered list from a card count ([#1323](https://github.com/Sealos/flint/issues/1323)) ([d5832c0](https://github.com/Sealos/flint/commit/d5832c0ad5d5d947bd577826aa776b9d6098b177))
* **home:** replay, compare and auto-record offer on problems and alerts ([#1471](https://github.com/Sealos/flint/issues/1471)) ([a4c4753](https://github.com/Sealos/flint/commit/a4c4753c6af0a3530f8a45dd78c8dc5911c324ce))
* **home:** show what happened since you last looked from incident history ([#1377](https://github.com/Sealos/flint/issues/1377)) ([eca07c1](https://github.com/Sealos/flint/commit/eca07c1437accb69fe12a720a132fd1330bb281e))
* **home:** sign in to clusters that share a credential source as one queue ([#1389](https://github.com/Sealos/flint/issues/1389)) ([e999bfb](https://github.com/Sealos/flint/commit/e999bfb2323e7078c1908014228e29f331e3b69c))
* **home:** summarize Kubernetes version skew across watched clusters ([#1375](https://github.com/Sealos/flint/issues/1375)) ([35574a1](https://github.com/Sealos/flint/commit/35574a131ae02ac4ada4f596f856c167794a0860))
* **karpenter:** show protection, limits and conditions ([#1364](https://github.com/Sealos/flint/issues/1364)) ([866455a](https://github.com/Sealos/flint/commit/866455adc839f93f50a5752338eec9ea26df8a43))
* **logs:** one workload's logs across the clusters of a set ([#1382](https://github.com/Sealos/flint/issues/1382)) ([38bc092](https://github.com/Sealos/flint/commit/38bc0922f31b03013fdd7d4e901513cc961fc953))
* **palette:** problems-first navigation with Go to Problem and Next/Previous Problem ([#1378](https://github.com/Sealos/flint/issues/1378)) ([a4777bb](https://github.com/Sealos/flint/commit/a4777bb6619b71aabc02e412a78dc64112bf7645))
* **problems:** report Argo CD and Flux sync and reconciliation failures as problems ([#1388](https://github.com/Sealos/flint/issues/1388)) ([7250bf3](https://github.com/Sealos/flint/commit/7250bf3b705d207827952a9023bc801dbe3e4326))
* **problems:** suppress problems with a reason and expiry, Helm pending threshold, rank new before old ([#1385](https://github.com/Sealos/flint/issues/1385)) ([f733c6d](https://github.com/Sealos/flint/commit/f733c6de19c242feed736d7ab4941fbbddb8a778))
* **sets:** let a cluster set hold up to the watch limit, keeping Open Together and fleet runs at five ([#1472](https://github.com/Sealos/flint/issues/1472)) ([8702a3b](https://github.com/Sealos/flint/commit/8702a3b5d876d6c8befcc209a0d5a31e6af4a708))
* **sets:** show Helm chart and app version drift across set members ([#1376](https://github.com/Sealos/flint/issues/1376)) ([3df9769](https://github.com/Sealos/flint/commit/3df97696f294ca0ad4ab2f85a0d6ab9df73f8879))


### Bug Fixes

* **alerts:** list an older Critical alert before newer warnings in a cluster menu ([#1351](https://github.com/Sealos/flint/issues/1351)) ([295d140](https://github.com/Sealos/flint/commit/295d140724f0f1a4c015b522d433dd9c1cf00ae9))
* **app:** 15 px text again, Cmd +/- text size, and a calmer Since you last looked ([#1384](https://github.com/Sealos/flint/issues/1384)) ([b28d6f4](https://github.com/Sealos/flint/commit/b28d6f4721f09228c3ef044a7e49a41356371001))
* **app:** keep the "N empty" row in place and open dimmed empty kinds below it ([#1291](https://github.com/Sealos/flint/issues/1291)) ([38d007d](https://github.com/Sealos/flint/commit/38d007d5be6e869ced663f33a9a3335ea022e120))
* **app:** show Cancel and the target server as soon as a cluster starts connecting ([#1352](https://github.com/Sealos/flint/issues/1352)) ([bac2661](https://github.com/Sealos/flint/commit/bac2661f4db2fe96cb2558bbb8a457f764e7f439))
* **ci:** name a focused sidebar button and stop leaking in problem object tests ([#1316](https://github.com/Sealos/flint/issues/1316)) ([cf1a6e8](https://github.com/Sealos/flint/commit/cf1a6e82f51db8d2e60d2970718a9659a9659d67))
* **core:** keep watched clusters watched while a set opens and closes ([#1393](https://github.com/Sealos/flint/issues/1393)) ([a337ce9](https://github.com/Sealos/flint/commit/a337ce938a38547aa33ac1d1cb06dc5412267fe7))
* **dashboard:** keep a card's recent metrics sample while a new feed waits for its first poll ([#1347](https://github.com/Sealos/flint/issues/1347)) ([3f1d13d](https://github.com/Sealos/flint/commit/3f1d13d2d04bbef84bcbd539ca76fe296f3f730d))
* **dashboard:** scroll keyboard focus into view in every dashboard section ([#1370](https://github.com/Sealos/flint/issues/1370)) ([961e97e](https://github.com/Sealos/flint/commit/961e97e25acf7dea69def82a229721f79274b8fb))
* **dock:** make the tab strip chevrons scroll one tab ([#1359](https://github.com/Sealos/flint/issues/1359)) ([0edf591](https://github.com/Sealos/flint/commit/0edf59141021279163663f87e14bc5dfc9e80b3d))
* **helm:** select the failed release a problem or alert opens ([#1350](https://github.com/Sealos/flint/issues/1350)) ([0f7696b](https://github.com/Sealos/flint/commit/0f7696be10af6760e89a30a6ab0a1576bffc5889))
* **home:** a keyboard row menu on problem rows with Logs, Record, Investigate and Snooze ([#1372](https://github.com/Sealos/flint/issues/1372)) ([a96d077](https://github.com/Sealos/flint/commit/a96d0779e50954e3e3b30960c531181d812139ad))
* **home:** card sparklines show Collecting, usage share, a fitted axis and the collected span ([#1381](https://github.com/Sealos/flint/issues/1381)) ([13f8123](https://github.com/Sealos/flint/commit/13f8123b402fb9a1d8e3ec3d00e147808ee91108))
* **home:** mute the waiting and no-metrics-server card notes ([#1367](https://github.com/Sealos/flint/issues/1367)) ([06390f9](https://github.com/Sealos/flint/commit/06390f938cb61840884974f3420f2ba08c9ebe4f))
* **home:** name the clusters that need sign-in in the problems status ([#1293](https://github.com/Sealos/flint/issues/1293)) ([b7b1d24](https://github.com/Sealos/flint/commit/b7b1d24bb44a164900c7ddc3e4cc8f4bf6e57626))
* **home:** raise a card's worry for warning events only above their threshold ([#1318](https://github.com/Sealos/flint/issues/1318)) ([6b3adfe](https://github.com/Sealos/flint/commit/6b3adfed584e81d3bc4d319505b9775c25340787))
* **home:** restore Home focus after dialogs, record problems and move across cards from the keyboard ([#1325](https://github.com/Sealos/flint/issues/1325)) ([2a3df43](https://github.com/Sealos/flint/commit/2a3df432ebe320ac2cde1b1aedb67ac316f6b053))
* **home:** show clusters that need sign-in as compact rows under Needs attention ([#1348](https://github.com/Sealos/flint/issues/1348)) ([2f0c366](https://github.com/Sealos/flint/commit/2f0c366f1b8b3a16e77670ae71f330e9f08c0373))
* **home:** show problems across clusters above the card grid ([#1322](https://github.com/Sealos/flint/issues/1322)) ([d0ead87](https://github.com/Sealos/flint/commit/d0ead877dc2a16415197118cc37007247d15f348))
* **lists:** show the filter's empty message before 'No problems found' with Problems on ([#1292](https://github.com/Sealos/flint/issues/1292)) ([d619685](https://github.com/Sealos/flint/commit/d6196850066f33368e4cb6b4d1de517d14175375))
* **logs:** keep Wrap, Errors and Save pinned on a narrow toolbar and chip active filters ([#1358](https://github.com/Sealos/flint/issues/1358)) ([9941de8](https://github.com/Sealos/flint/commit/9941de84a885b3235f01cb2f08fc720eaff2e3b1))
* **nav:** highlight Overview while the set dashboard is open ([#1362](https://github.com/Sealos/flint/issues/1362)) ([584644c](https://github.com/Sealos/flint/commit/584644ce0778c48b84710f4917e487484e984e0a))
* **rollout:** stop following only the chosen rollout, in its own window ([#1356](https://github.com/Sealos/flint/issues/1356)) ([eff9ccd](https://github.com/Sealos/flint/commit/eff9ccd3fce2d2bfc7b3e6e08d1f42712ad04897)), closes [#1330](https://github.com/Sealos/flint/issues/1330)
* **set-dashboard:** add View all to the problem list past 20 rows ([#1368](https://github.com/Sealos/flint/issues/1368)) ([c034a79](https://github.com/Sealos/flint/commit/c034a798aee3a28a0f836afce8df4a641d4d687b))
* **set-dashboard:** let total tiles grow so labels and counts fit ([#1371](https://github.com/Sealos/flint/issues/1371)) ([16b1386](https://github.com/Sealos/flint/commit/16b138621bac69c5a20fe36b6f87fcf609b3713a))
* **ui:** draw cluster colour tags as squares and keep tag colours apart from danger and warning ([#1319](https://github.com/Sealos/flint/issues/1319)) ([644e50e](https://github.com/Sealos/flint/commit/644e50e5549100774b0bce4f2bfdd092e17aa6f7))
* **ui:** draw the destructive confirm button as danger and say Enter cancels ([#1354](https://github.com/Sealos/flint/issues/1354)) ([6cc12c4](https://github.com/Sealos/flint/commit/6cc12c4523866d29b5c83ff85bcfa98701088cfe))
* **yaml:** ask before Cancel discards a changed draft ([#1355](https://github.com/Sealos/flint/issues/1355)) ([bfaab2e](https://github.com/Sealos/flint/commit/bfaab2e71716af8ff7720f60d1ab87b9b0572b43)), closes [#1328](https://github.com/Sealos/flint/issues/1328)

## [0.12.1](https://github.com/Sealos/flint/compare/v0.12.0...v0.12.1) (2026-12-17)


### Bug Fixes

* **app:** draw Home card sparklines over the last hour with span label and threshold ([#1287](https://github.com/Sealos/flint/issues/1287)) ([9da93b9](https://github.com/Sealos/flint/commit/9da93b98fa81eddc7b572765546cf8a39c089be5))
* **app:** make the selected and focused list row distinct from hover ([#1278](https://github.com/Sealos/flint/issues/1278)) ([e9c1214](https://github.com/Sealos/flint/commit/e9c121444862111449bfaff343d1cffba861f6cf))
* **app:** show display names in Home coverage notes and Recordings ([#1283](https://github.com/Sealos/flint/issues/1283)) ([893705e](https://github.com/Sealos/flint/commit/893705ea7d6ba53dab015871269744a03cfaa250))
* **app:** tell problem counts from totals in count badges ([#1289](https://github.com/Sealos/flint/issues/1289)) ([b9b38a3](https://github.com/Sealos/flint/commit/b9b38a3344fcd0b4bbbb1238f895b3d9fd841910))
* **app:** visible list filter with shortcut, namespace button and N of M count ([#1286](https://github.com/Sealos/flint/issues/1286)) ([5ac1238](https://github.com/Sealos/flint/commit/5ac12382c94d1951fe1014ce8fd36f45ea6a4e7a))
* **home:** drop the repeated not-watched state and dead hover on Home rows ([#1279](https://github.com/Sealos/flint/issues/1279)) ([2ec93d8](https://github.com/Sealos/flint/commit/2ec93d8b4d43c60a0784f0a1b8e36b4921f5dc2d))
* **lists:** explain the Status sort order in its header tooltip ([#1288](https://github.com/Sealos/flint/issues/1288)) ([35b8904](https://github.com/Sealos/flint/commit/35b8904601ecb47796dd6ff8bd6670ff49d927b5))
* **recordings:** leave no row when a start is refused for capacity ([#1276](https://github.com/Sealos/flint/issues/1276)) ([a217e42](https://github.com/Sealos/flint/commit/a217e4240b9eb859a807ed3999f7a229073bd67a))
* **sidebar:** let the tab key reach the sidebar's buttons ([#1282](https://github.com/Sealos/flint/issues/1282)) ([928d280](https://github.com/Sealos/flint/commit/928d280b79292e0494823c4b88bafd6c5e083e66))
* **ui:** one severity colour scheme across sidebar, nav, Home cards and problem list ([#1290](https://github.com/Sealos/flint/issues/1290)) ([c86f8f9](https://github.com/Sealos/flint/commit/c86f8f9a449a1ed82b14bd6cb65c2db567b8d8ec))

## [0.12.0](https://github.com/Sealos/flint/compare/v0.11.0...v0.12.0) (2026-12-14)


### Features

* **app:** explain the CPU and memory bars in list headers and separate the two columns ([#1237](https://github.com/Sealos/flint/issues/1237)) ([7cdb97a](https://github.com/Sealos/flint/commit/7cdb97acd0118068696df7819b2538ef790529e1))
* **app:** separate toolbar status chips from actions and show toggle state ([#1250](https://github.com/Sealos/flint/issues/1250)) ([7737ee8](https://github.com/Sealos/flint/commit/7737ee86fc017b60148735ade1ac415f2fdec692))
* **app:** set Unlock apart from read actions in the detail header ([#1245](https://github.com/Sealos/flint/issues/1245)) ([3851e7f](https://github.com/Sealos/flint/commit/3851e7f229a6d9bebb4b0c273f6eb2cbc6f7e783))


### Bug Fixes

* **app:** align Home's cluster set and watched cards on one grid ([#1234](https://github.com/Sealos/flint/issues/1234)) ([2553f51](https://github.com/Sealos/flint/commit/2553f5115ec7656bd6591f58d47a55463f38a26a))
* **app:** collapse nav kinds only when it hides two or more, keep their order and label why ([#1239](https://github.com/Sealos/flint/issues/1239)) ([46efebd](https://github.com/Sealos/flint/commit/46efebd702b632cdf0ee2a97782e824ed34def26))
* **app:** fade dialogs in instead of sliding them down from the top ([#1247](https://github.com/Sealos/flint/issues/1247)) ([25ae35f](https://github.com/Sealos/flint/commit/25ae35fbc1cc4f0c52cd4dd29ede1fcdd7311d1d))
* **app:** keep the cluster name when fitting a sidebar subtitle for long EKS ARNs ([#1242](https://github.com/Sealos/flint/issues/1242)) ([20acf06](https://github.com/Sealos/flint/commit/20acf06ad2b4237a3bd674e1dcca3db73cf67624))
* **app:** keep the overview range, clarify chart keys, Starred colour and card count names ([#1236](https://github.com/Sealos/flint/issues/1236)) ([84dc023](https://github.com/Sealos/flint/commit/84dc0233a1072b73ba32488a565d9175b803b83d))
* **app:** muted dash for missing metrics and one AGE precision in lists ([#1249](https://github.com/Sealos/flint/issues/1249)) ([ad60991](https://github.com/Sealos/flint/commit/ad60991a24d5d8681133065bc0608dab67f9cf52))
* **app:** name sidebar states for connecting, session-off and Recordings selection ([#1251](https://github.com/Sealos/flint/issues/1251)) ([9e73821](https://github.com/Sealos/flint/commit/9e73821f8ae1bc7cc752a7457bed69e9fd0a5f08))
* **app:** name what the detail usage rings measure ([#1241](https://github.com/Sealos/flint/issues/1241)) ([adf8ec7](https://github.com/Sealos/flint/commit/adf8ec7e13d3e2b1a5d690eb0f41156e41adc090))
* **app:** pressing Enter keeps an unsaved set instead of discarding it ([#1235](https://github.com/Sealos/flint/issues/1235)) ([1fae811](https://github.com/Sealos/flint/commit/1fae811c40a5d2c666647b968316a1dfef406b2b))
* **app:** re-read the Helm tab when a Helm problem changes or is opened ([#1266](https://github.com/Sealos/flint/issues/1266)) ([76d5d5b](https://github.com/Sealos/flint/commit/76d5d5b9e06493ac9f029ddb00dd299f10863995))
* **app:** recheck Open and Investigate in the alerts menu when the kubeconfig changes ([#1254](https://github.com/Sealos/flint/issues/1254)) ([eca0642](https://github.com/Sealos/flint/commit/eca0642c4f7424647bb983e62e7ac8d6d3900114))
* **app:** say why cluster set members are not fully checked on Home ([#1256](https://github.com/Sealos/flint/issues/1256)) ([b1a9891](https://github.com/Sealos/flint/commit/b1a98916a4883b6f9b5ea1eb71a2aac637d20980))
* **app:** show disabled reasons once in the row menu and disable alert Open earlier ([#1238](https://github.com/Sealos/flint/issues/1238)) ([85817f5](https://github.com/Sealos/flint/commit/85817f5ed6bab3a4c9f11ea89889d80c0ffbe90c))
* **app:** show one reason line on Home cards that cannot be counted and say why problem data is missing ([#1253](https://github.com/Sealos/flint/issues/1253)) ([75d9776](https://github.com/Sealos/flint/commit/75d97766f5006a67fcbc1ac2c488b09fcc67ea5c))
* **app:** show Saved Sets, New Cluster Set and Settings as sidebar controls ([#1258](https://github.com/Sealos/flint/issues/1258)) ([0ba60b2](https://github.com/Sealos/flint/commit/0ba60b20e2b07c7543fc516b76a5ced4bfa8d9d4))
* **app:** show why a kept cluster can't be reached on Home ([#1248](https://github.com/Sealos/flint/issues/1248)) ([c5a29db](https://github.com/Sealos/flint/commit/c5a29dbbe5b3b26c490ca4bdfb5196196d06bfff))
* **app:** size list columns to their content and stretch them beside the detail pane ([#1257](https://github.com/Sealos/flint/issues/1257)) ([d44784c](https://github.com/Sealos/flint/commit/d44784c7bd1fec9bc352f25f0ac6ddcceb224230))
* **core:** keep the refused-namespaces note on a Helm list that also runs out of time ([#1252](https://github.com/Sealos/flint/issues/1252)) ([00327b4](https://github.com/Sealos/flint/commit/00327b455534f25ac1d98385eb2a87ed7c6f47cd))
* **core:** read kept exec-plugin clusters at once after launch ([#1240](https://github.com/Sealos/flint/issues/1240)) ([b39a5f6](https://github.com/Sealos/flint/commit/b39a5f61ce6e182f0eca67cca09a41d4fdca98aa))
* count problems once per object in every view ([#1269](https://github.com/Sealos/flint/issues/1269)) ([f43f4aa](https://github.com/Sealos/flint/commit/f43f4aa10bf8b80b191040272ff2113b522e2939))
* keep cluster state and values in step across sidebar, Home and cluster screens ([#1262](https://github.com/Sealos/flint/issues/1262)) ([cb9039a](https://github.com/Sealos/flint/commit/cb9039a76f67c06003a247df45411fe92b13c286))
* **recordings:** bind Record to the whole definition and the object's uid, and list interrupted recordings ([#1255](https://github.com/Sealos/flint/issues/1255)) ([d69600f](https://github.com/Sealos/flint/commit/d69600fb4b4f8857f384ed8cea77c99b707e8481))
* **recordings:** show recording starts and ends at once from core-published state ([#1270](https://github.com/Sealos/flint/issues/1270)) ([1db16ff](https://github.com/Sealos/flint/commit/1db16ffcc1644b28948464cc1d3d337fb21f06a9))

## [0.11.0](https://github.com/Sealos/flint/compare/v0.10.0...v0.11.0) (2026-12-13)


### Features

* **app:** add Show Alerts to the View menu ([#1135](https://github.com/Sealos/flint/issues/1135)) ([e9f495c](https://github.com/Sealos/flint/commit/e9f495c2c3206ee85b6a4877878704efe3c576bc)), closes [#1065](https://github.com/Sealos/flint/issues/1065)
* **app:** follow a single cluster's rollout after a scale, restart or apply ([#1119](https://github.com/Sealos/flint/issues/1119)) ([b829c6c](https://github.com/Sealos/flint/commit/b829c6cecfe46dfd9818ae8511031a2c2b84846f))
* **app:** keep incident history across restarts ([#1110](https://github.com/Sealos/flint/issues/1110)) ([af6eaed](https://github.com/Sealos/flint/commit/af6eaed4179a13716e4d9711571c392e43b97034))
* **app:** list recordings and open one as a timeline of events, usage and logs ([#1139](https://github.com/Sealos/flint/issues/1139)) ([a1ebbb8](https://github.com/Sealos/flint/commit/a1ebbb8e0022aa09a97234533e89097cada29264))
* **app:** range picker, threshold line and keyboard readout on dashboard history charts ([#1105](https://github.com/Sealos/flint/issues/1105)) ([9bf8abf](https://github.com/Sealos/flint/commit/9bf8abf866f5d5b1b857dc3fc47414062ff6b90e))
* **app:** rank cluster sets by their members' problems and edit set members ([#1115](https://github.com/Sealos/flint/issues/1115)) ([3cc7911](https://github.com/Sealos/flint/commit/3cc7911d4ddf20f9f0990738d18bfae0e00d3424))
* **app:** record a workload or pod from the UI, and stop, star and delete recordings ([#1201](https://github.com/Sealos/flint/issues/1201)) ([b1eaefb](https://github.com/Sealos/flint/commit/b1eaefb2c87fbaecd908bfd246d3d00407fc590a)), closes [#1200](https://github.com/Sealos/flint/issues/1200)
* **app:** search every set member with Cmd-P and Open Kind, and filter a set by namespace ([#1116](https://github.com/Sealos/flint/issues/1116)) ([801d1a9](https://github.com/Sealos/flint/commit/801d1a9f7e5ea142600743c74cf57a1299083ce7))
* **app:** show each cluster's colour tag and protection on write confirmations ([#1138](https://github.com/Sealos/flint/issues/1138)) ([c6e8092](https://github.com/Sealos/flint/commit/c6e80923755a6ed7ef49d2bdaea2ba8b438ef6ed)), closes [#1072](https://github.com/Sealos/flint/issues/1072)
* **app:** show pods and usage columns in cluster set lists ([#1130](https://github.com/Sealos/flint/issues/1130)) ([a32892c](https://github.com/Sealos/flint/commit/a32892ca0765ea0de38142e8a84c215a7d920a51))
* **app:** space toggles members in Choose Clusters and Compare stays inside a set ([#1128](https://github.com/Sealos/flint/issues/1128)) ([a74ceeb](https://github.com/Sealos/flint/commit/a74ceeb4c10b27fa73ffe9671b4b0a57aa6baace))
* **app:** trigger a CronJob now through the reviewed write path ([#1113](https://github.com/Sealos/flint/issues/1113)) ([2d9b236](https://github.com/Sealos/flint/commit/2d9b2365b663667d992b9bd0e6a75125618edd60))
* **app:** undo a Deployment's rollout to the previous revision with a diff ([#1129](https://github.com/Sealos/flint/issues/1129)) ([cd279f9](https://github.com/Sealos/flint/commit/cd279f96a52be5745d2237ac42d2a2f291ae634b))
* **app:** unsnooze an alert and choose how long to snooze it ([#1122](https://github.com/Sealos/flint/issues/1122)) ([74a5833](https://github.com/Sealos/flint/commit/74a583378097aa11bf26b7974bb76e09cc7a5b28))
* **app:** watch a cluster set as one unit ([#1089](https://github.com/Sealos/flint/issues/1089)) ([2330015](https://github.com/Sealos/flint/commit/233001513e936ffa262dc5c47f5ff37153ecaf53))
* **core:** build a namespace's ownership tree for the resource diagram ([#1147](https://github.com/Sealos/flint/issues/1147)) ([7b84da2](https://github.com/Sealos/flint/commit/7b84da22b7789415e85e9cf035fdda21ae60fad9))
* **core:** read Helm releases natively, without the helm binary ([#1108](https://github.com/Sealos/flint/issues/1108)) ([0c677bb](https://github.com/Sealos/flint/commit/0c677bb99b3aba91c3f6765192ec66ff074ef2c7))
* **core:** record a workload automatically when it gets into trouble ([#1143](https://github.com/Sealos/flint/issues/1143)) ([e3c8606](https://github.com/Sealos/flint/commit/e3c8606dbebeddb7de8daf3d2c529e108d72c601))
* **core:** record a workload's logs, events and usage to local storage ([#1131](https://github.com/Sealos/flint/issues/1131)) ([5e4a723](https://github.com/Sealos/flint/commit/5e4a723aa6b6f0320c486441cafdde504aee9242))
* **core:** report failed and stuck Helm releases as problems ([#1121](https://github.com/Sealos/flint/issues/1121)) ([040949f](https://github.com/Sealos/flint/commit/040949f082ac46a28867a048619be4b0924b48b9)), closes [#1088](https://github.com/Sealos/flint/issues/1088)


### Bug Fixes

* **app:** act on more than five clusters from Home, show the fleet delete blast radius, guard only written members ([#1175](https://github.com/Sealos/flint/issues/1175)) ([56259f1](https://github.com/Sealos/flint/commit/56259f1794d1cacc04a4d2cd30a72d8ae4bb6032))
* **app:** arrow keys enter and leave every Alerts inbox level on either side ([#1202](https://github.com/Sealos/flint/issues/1202)) ([17d8dfa](https://github.com/Sealos/flint/commit/17d8dfaf0571fadb8f20fb98daf902fcbeea5107))
* **app:** detail pane conditions, workload usage and containers, set list old revisions ([#1174](https://github.com/Sealos/flint/issues/1174)) ([baa144f](https://github.com/Sealos/flint/commit/baa144f3c27688cae1793c1d504b537b55983f75))
* **app:** fit the list beside the detail pane and wrap read-only yaml ([#1134](https://github.com/Sealos/flint/issues/1134)) ([158a6c2](https://github.com/Sealos/flint/commit/158a6c23476c6d2e517157fa0ddea79d7bce3862))
* **app:** fix negative-polarity condition colors, focus rings, recordings keymap, and site contrast ([#1192](https://github.com/Sealos/flint/issues/1192)) ([8d84b3f](https://github.com/Sealos/flint/commit/8d84b3fda2d7e564c2aa17aea3c14cea7c38427b))
* **app:** group the Alerts inbox by cluster and label every action ([#1173](https://github.com/Sealos/flint/issues/1173)) ([7045e16](https://github.com/Sealos/flint/commit/7045e16d1f17197587a6e9dc6f725e0ead648874))
* **app:** keyboard access in the multi-cluster screens ([#1111](https://github.com/Sealos/flint/issues/1111)) ([c48901d](https://github.com/Sealos/flint/commit/c48901d91c6b0a70ffd796e85ddcb3ace7880afc))
* **app:** layout and wording fixes from the e2e screenshots ([#1127](https://github.com/Sealos/flint/issues/1127)) ([148d6fe](https://github.com/Sealos/flint/commit/148d6fe7270b6b9c8b171a7459cc3d260276a7a3))
* **app:** open a Home problem after leaving a cluster set ([#1142](https://github.com/Sealos/flint/issues/1142)) ([9095cdf](https://github.com/Sealos/flint/commit/9095cdf3f075eaab9f0da348945980386ce1a232))
* **app:** press the part of a wide list row in view in automation clicks ([#1114](https://github.com/Sealos/flint/issues/1114)) ([09c78fb](https://github.com/Sealos/flint/commit/09c78fb6ecb2d73cb517a2fbfbcb2eba727d9a03))
* **app:** show Helm releases without reading every record first ([#1180](https://github.com/Sealos/flint/issues/1180)) ([ee2d01b](https://github.com/Sealos/flint/commit/ee2d01b794d6bba9bb6158f3f529d0a7194ec4ec))
* bound navigation section state and terminal scrollback ([#1145](https://github.com/Sealos/flint/issues/1145)) ([1dfd252](https://github.com/Sealos/flint/commit/1dfd2526039a14bd428a5b29479f240f94d510a2))
* **core:** keep recordings complete, follow live replay and evict in steps ([#1193](https://github.com/Sealos/flint/issues/1193)) ([34340bb](https://github.com/Sealos/flint/commit/34340bb7f402dfee4f3b077b5caf9efcadaf7a2d)), closes [#1163](https://github.com/Sealos/flint/issues/1163) [#1161](https://github.com/Sealos/flint/issues/1161) [#1155](https://github.com/Sealos/flint/issues/1155)
* **core:** keep the alert pass linear with thousands of unverified targets ([#1182](https://github.com/Sealos/flint/issues/1182)) ([8e1aa9c](https://github.com/Sealos/flint/commit/8e1aa9c5f63dc3b9db9660cce93ec137c13fcf56))
* **core:** purge only the removed context's incidents, not a same-named one ([#1124](https://github.com/Sealos/flint/issues/1124)) ([ba60b84](https://github.com/Sealos/flint/commit/ba60b84bd8d382712a820c8941b57cc67c541db7))
* **core:** redact PEM blocks after credential keys and harden recording/write/read edge cases ([#1191](https://github.com/Sealos/flint/issues/1191)) ([3077068](https://github.com/Sealos/flint/commit/3077068459ac59f4762077d09b73a7d6133b2221))
* **deps:** move off yanked serde 1.0.229 ([#1195](https://github.com/Sealos/flint/issues/1195)) ([07b5cc4](https://github.com/Sealos/flint/commit/07b5cc48efe714f34fd287786ad2647f5d74a047))
* **deps:** update serde_json for RUSTSEC-2026-0649 and RUSTSEC-2026-0650 ([#1140](https://github.com/Sealos/flint/issues/1140)) ([cdb053a](https://github.com/Sealos/flint/commit/cdb053a4ff5670e4b319e4a21b3ea8ccb048e80f))


### Performance

* **core:** poll Warning events, claims and pod usage only while something reads them ([#1181](https://github.com/Sealos/flint/issues/1181)) ([3d0ae5c](https://github.com/Sealos/flint/commit/3d0ae5c4926a0e1e395fb5f5db8f0366c37d8c56))
* **core:** trim terminal history before widening and skip exact-fit rows when compacting ([#1198](https://github.com/Sealos/flint/issues/1198)) ([522713a](https://github.com/Sealos/flint/commit/522713a39cc145a5c4f40822760edc3cde409655))

## [0.10.0](https://github.com/Sealos/flint/compare/v0.9.0...v0.10.0) (2026-12-03)


### Features

* **app:** an alert inbox with acknowledge ([#1095](https://github.com/Sealos/flint/issues/1095)) ([80d6b11](https://github.com/Sealos/flint/commit/80d6b1198a9ac105eb20361c9d7f8623c311144c))
* **app:** choose clusters with Space and keep Enter from connecting while choosing ([#1100](https://github.com/Sealos/flint/issues/1100)) ([626baed](https://github.com/Sealos/flint/commit/626baed278eab00621b8b68d9df1b3a03d059baf))
* **app:** fleet runs keep going in the background with a report you can reopen ([#1092](https://github.com/Sealos/flint/issues/1092)) ([d3e288b](https://github.com/Sealos/flint/commit/d3e288bd5d7e5e1875b95855fa321680f3c90142))
* **app:** show the blast radius before destructive writes ([#1094](https://github.com/Sealos/flint/issues/1094)) ([2012cca](https://github.com/Sealos/flint/commit/2012cca208e8a80487c4f3f586621675a0316ee6))
* **app:** snooze an alert and send a test notification from settings ([#1101](https://github.com/Sealos/flint/issues/1101)) ([63759be](https://github.com/Sealos/flint/commit/63759be95672ab6ab04f98d421323130045f7616))
* **app:** start a fleet action from Home's problem list ([#1106](https://github.com/Sealos/flint/issues/1106)) ([95f9adf](https://github.com/Sealos/flint/commit/95f9adf8a80c7c22039085e3e9d5f7e5e0b63f0e))
* **app:** suspend and resume a CronJob through the reviewed write path ([#1103](https://github.com/Sealos/flint/issues/1103)) ([d7d48e0](https://github.com/Sealos/flint/commit/d7d48e0f19559c69284349fc8fd2417d6149c9a8))
* **app:** switch clusters fast with Cmd-K and find kinds by short name ([#1090](https://github.com/Sealos/flint/issues/1090)) ([5440ff8](https://github.com/Sealos/flint/commit/5440ff8f4d97a8384580685bc72c6cf83e6dc861))


### Bug Fixes

* **app:** ask before alert clicks, stop watching and leaving a set end port-forwards ([#1096](https://github.com/Sealos/flint/issues/1096)) ([89cfd0e](https://github.com/Sealos/flint/commit/89cfd0e7b9d86f64d1fe003cff29fc5f12a181a9))
* **app:** ask before ending port-forwards from a notification click and on turning off background sign-in ([#1104](https://github.com/Sealos/flint/issues/1104)) ([1fc9313](https://github.com/Sealos/flint/commit/1fc93130a08b911b917bf0692e12b02ed32d7506))
* **app:** dashboard tiles follow their thresholds and say why data is missing ([#1093](https://github.com/Sealos/flint/issues/1093)) ([6eb560e](https://github.com/Sealos/flint/commit/6eb560e53cb479dbe2d6eb5b1b4d3d498376dc5f))
* **app:** helm releases show status and stay readable when a read fails ([#1087](https://github.com/Sealos/flint/issues/1087)) ([7f54a9f](https://github.com/Sealos/flint/commit/7f54a9f41c5445c864ea17a2944e6830e397d9ea))
* **app:** let Esc leave the empty cluster filter and walk its Tab stop in UP-33 ([#1097](https://github.com/Sealos/flint/issues/1097)) ([fd9c2b3](https://github.com/Sealos/flint/commit/fd9c2b3cdbbe17aa8cc542149ec3f6b86e45791d))
* **app:** sort lists by health and keep columns reachable at narrow widths ([#1091](https://github.com/Sealos/flint/issues/1091)) ([19bdf93](https://github.com/Sealos/flint/commit/19bdf93a4156e5abc7f978e439a43ba6c3afca33))
* **app:** update alert center tests to the delivery API ([#1102](https://github.com/Sealos/flint/issues/1102)) ([ef5d3e9](https://github.com/Sealos/flint/commit/ef5d3e9550286aac7c53cc6c85920e06b7a0d66f))
* **release:** separate the docker env flags in the clean Ubuntu smoke test ([#1098](https://github.com/Sealos/flint/issues/1098)) ([74f8c2c](https://github.com/Sealos/flint/commit/74f8c2cc3c998b0f47336bf06de7cd46f59efabf))

## [0.9.0](https://github.com/Sealos/flint/compare/v0.8.0...v0.9.0) (2026-12-03)


### ⚠ BREAKING CHANGES

* remove the MCP server and the Expose to AI surface ([#1029](https://github.com/Sealos/flint/issues/1029))

### Features

* **app:** external secrets across a cluster set ([#1018](https://github.com/Sealos/flint/issues/1018)) ([6995b3d](https://github.com/Sealos/flint/commit/6995b3d9e578bbb672eb8790ea486d4d51551a38))
* **app:** honest cluster status, problem badges and a filter in the sidebar ([#1081](https://github.com/Sealos/flint/issues/1081)) ([7e0f0b1](https://github.com/Sealos/flint/commit/7e0f0b18aaaebe04695eddfc37ebcc541db27fec))
* **app:** keep background sign-in consent across restarts ([#1027](https://github.com/Sealos/flint/issues/1027)) ([02c1b42](https://github.com/Sealos/flint/commit/02c1b421fcecc52ec1947c8819db75a554fb96a2))
* **app:** keep watching after the last window closes ([#1061](https://github.com/Sealos/flint/issues/1061)) ([f5ea3bd](https://github.com/Sealos/flint/commit/f5ea3bd8ec79eb308fcc31adcfaee0361f66b7d4))
* **app:** open the failing object from an alert ([#1078](https://github.com/Sealos/flint/issues/1078)) ([7fdcc31](https://github.com/Sealos/flint/commit/7fdcc31eddfcce0176baecc1463cc0b73f00ce9d)), closes [#210](https://github.com/Sealos/flint/issues/210)
* **app:** problems, pods, CPU and memory columns on the Namespaces list ([#1020](https://github.com/Sealos/flint/issues/1020)) ([bfb3ae1](https://github.com/Sealos/flint/commit/bfb3ae1c205ee84adf015ea7e7d433f149e06fe5)), closes [#195](https://github.com/Sealos/flint/issues/195)
* **app:** publish the Helm tab's pane lines in the automation state ([#1025](https://github.com/Sealos/flint/issues/1025)) ([2817709](https://github.com/Sealos/flint/commit/281770936f68461c5841c5f20df13ab5a0240b30))
* **app:** refresh External Secrets ([#1019](https://github.com/Sealos/flint/issues/1019)) ([e6591ee](https://github.com/Sealos/flint/commit/e6591ee1172fef6a4f05487a150dbc41b5344e04))
* **app:** row menu on cluster-set rows ([#1006](https://github.com/Sealos/flint/issues/1006)) ([3f7ee50](https://github.com/Sealos/flint/commit/3f7ee506168ed8ea7f5d3468594e4dbdebd96771)), closes [#1000](https://github.com/Sealos/flint/issues/1000)
* **app:** select port-forward rows and open their menu by keyboard ([#1028](https://github.com/Sealos/flint/issues/1028)) ([393ce2a](https://github.com/Sealos/flint/commit/393ce2ab86a95a3623c4e182d1112ea844206f35))
* **app:** show coverage and data age on Home ([#1076](https://github.com/Sealos/flint/issues/1076)) ([689289e](https://github.com/Sealos/flint/commit/689289e3b8f5d44464b4b4667cc0c1efcfe5df97))
* **app:** show Open in Browser only on HTTP ports ([#1013](https://github.com/Sealos/flint/issues/1013)) ([1ea03a8](https://github.com/Sealos/flint/commit/1ea03a8ed509d1ca51b68d96cf2a6a7d64d42ea0))
* **app:** turn alerts on when a cluster is kept watching ([#1063](https://github.com/Sealos/flint/issues/1063)) ([e652a0e](https://github.com/Sealos/flint/commit/e652a0e8c3f4b805c32f98d5fd8799b238251d2a)), closes [#210](https://github.com/Sealos/flint/issues/210)
* **core:** report External Secrets problems ([#974](https://github.com/Sealos/flint/issues/974)) ([19108f3](https://github.com/Sealos/flint/commit/19108f357878331f8a38e64f13f1a27a538d5bbf))
* remove the MCP server and the Expose to AI surface ([#1029](https://github.com/Sealos/flint/issues/1029)) ([1c5d8d0](https://github.com/Sealos/flint/commit/1c5d8d020ec2757df14db7d0b62e2aae5cf0b360)), closes [#1017](https://github.com/Sealos/flint/issues/1017)


### Bug Fixes

* **app:** align usage bars in list CPU and memory columns ([#1008](https://github.com/Sealos/flint/issues/1008)) ([53e4d6f](https://github.com/Sealos/flint/commit/53e4d6f5750f3245f00d61fd93dd27b7701c0ec8)), closes [#1007](https://github.com/Sealos/flint/issues/1007)
* **app:** ask before ending port-forwards ([#1084](https://github.com/Sealos/flint/issues/1084)) ([f279b27](https://github.com/Sealos/flint/commit/f279b27c708684979e2dba972a8028d8c61658bc))
* **app:** ask before multi-line pastes and closing a running shell ([#1077](https://github.com/Sealos/flint/issues/1077)) ([ea62009](https://github.com/Sealos/flint/commit/ea62009c4526055c8db1adcd074722ee71df8030))
* **app:** finish the external secrets screen for cluster sets ([#1030](https://github.com/Sealos/flint/issues/1030)) ([27e72ed](https://github.com/Sealos/flint/commit/27e72ed97635355820f1246ecae5d0f149997adb))
* **app:** keep a cluster watched after disconnect ([#1062](https://github.com/Sealos/flint/issues/1062)) ([ab460c6](https://github.com/Sealos/flint/commit/ab460c6d4719ae40ba420206903c092872a6ebfc))
* **app:** keep a set's list from reflowing under a row menu ([#1026](https://github.com/Sealos/flint/issues/1026)) ([e570550](https://github.com/Sealos/flint/commit/e570550998c46cd06d6a2d9010ed8d070ace46ce))
* **app:** keep log evidence across range changes, saves and pod replacement ([#1080](https://github.com/Sealos/flint/issues/1080)) ([237918a](https://github.com/Sealos/flint/commit/237918a7048ec651d222befd5cebd5ec72d9f1b8)), closes [#23](https://github.com/Sealos/flint/issues/23)
* **app:** kinds-in-use edge cases after cluster, discovery and membership changes ([#1005](https://github.com/Sealos/flint/issues/1005)) ([c824b2b](https://github.com/Sealos/flint/commit/c824b2b321f2bf69d9705c9d39c1741ae743580a))
* **app:** make enter cancel a scale to zero ([#1051](https://github.com/Sealos/flint/issues/1051)) ([f04469d](https://github.com/Sealos/flint/commit/f04469dcbf77663f0669fb9d2b2a78b7930d92bd)), closes [#134](https://github.com/Sealos/flint/issues/134)
* **app:** make enter cancel every write to zero and delete only the reviewed version ([#1059](https://github.com/Sealos/flint/issues/1059)) ([368ecf8](https://github.com/Sealos/flint/commit/368ecf83604aec66c40992d75066b22e66a81298)), closes [#134](https://github.com/Sealos/flint/issues/134)
* **app:** name the cluster in the metrics-server install command ([#1057](https://github.com/Sealos/flint/issues/1057)) ([2db77a9](https://github.com/Sealos/flint/commit/2db77a949a965f1f3b96caaf5bc817945b1464a1))
* **core:** alert when a watched cluster never connects ([#1060](https://github.com/Sealos/flint/issues/1060)) ([3a8c47b](https://github.com/Sealos/flint/commit/3a8c47b7f68e49070936dc63bfa5bbba40c2f0e6))
* **core:** count namespace problems for readable namespaces under limited access ([#1033](https://github.com/Sealos/flint/issues/1033)) ([2e7eefd](https://github.com/Sealos/flint/commit/2e7eefd77d702626029dca153fc6c9d28f4ad100))
* **core:** keep alerting when part of a cluster cannot be checked ([#1079](https://github.com/Sealos/flint/issues/1079)) ([9adee22](https://github.com/Sealos/flint/commit/9adee22ee6b8e7a1006e9e22c9253e418c88425a))
* **core:** open namespaces in a cluster set without a crash ([#1058](https://github.com/Sealos/flint/issues/1058)) ([d27db5a](https://github.com/Sealos/flint/commit/d27db5a34b373dca4da428a8120f40fbad604dd1))
* **core:** show where settings.toml stops parsing under a running app ([#1054](https://github.com/Sealos/flint/issues/1054)) ([f112c3f](https://github.com/Sealos/flint/commit/f112c3f6f6f2954754481aadd30c0dc80913a83b))
* **core:** sort integers exactly in single-cluster lists ([#1012](https://github.com/Sealos/flint/issues/1012)) ([5aa0acb](https://github.com/Sealos/flint/commit/5aa0acbaa0ff23ca74c4e4fec742e41af275e922))
* **e2e:** tell the core's External Secrets watches apart from the reads and refreshes under test ([#1049](https://github.com/Sealos/flint/issues/1049)) ([002d756](https://github.com/Sealos/flint/commit/002d75628141a24aaed21af79c8cd775b527b767))
* **release:** notice texts for kube 5.2.0 ([#1022](https://github.com/Sealos/flint/issues/1022)) ([9bad778](https://github.com/Sealos/flint/commit/9bad778d82105836e7f81e2916317d9728d3e75f))


### Performance

* **app:** adopt the gpui-fast backend ([#947](https://github.com/Sealos/flint/issues/947)) ([f353f72](https://github.com/Sealos/flint/commit/f353f7266158169bccb239f68a61801c890aa822))
* **app:** back off pod relists for a workload whose status keeps changing ([#1034](https://github.com/Sealos/flint/issues/1034)) ([d0e9610](https://github.com/Sealos/flint/commit/d0e9610810049f5fc59b22683bea6edb20a4180b)), closes [#1024](https://github.com/Sealos/flint/issues/1024)

## [0.8.0](https://github.com/Sealos/flint/compare/v0.7.0...v0.8.0) (2026-12-02)


### Features

* **app:** collapse the cluster and navigation panes ([#984](https://github.com/Sealos/flint/issues/984)) ([cec6007](https://github.com/Sealos/flint/commit/cec60071326c9b8bc8d91f17b7508ac9a87cc92e))
* **app:** copy name, show pods and cronjob logs in the row menu ([#955](https://github.com/Sealos/flint/issues/955)) ([5492086](https://github.com/Sealos/flint/commit/5492086b1c04b0708bdd0b3ccb90892055a3c2c9))
* **app:** cross-cluster problem list on Home and set dashboards ([#899](https://github.com/Sealos/flint/issues/899)) ([d01a4fc](https://github.com/Sealos/flint/commit/d01a4fc04679c81aaa2c6035a8d058f00f11e2f4)), closes [#887](https://github.com/Sealos/flint/issues/887)
* **app:** external secrets screen ([#963](https://github.com/Sealos/flint/issues/963)) ([f3c8a90](https://github.com/Sealos/flint/commit/f3c8a904d58da46d7c59d9a3208e9697e0e999fa))
* **app:** hide old ReplicaSet revisions ([#980](https://github.com/Sealos/flint/issues/980)) ([e1cb52b](https://github.com/Sealos/flint/commit/e1cb52bf35663ef9d91d7e782caab4744fd2f1cd))
* **app:** inline validation in the YAML editor ([#930](https://github.com/Sealos/flint/issues/930)) ([2f355ce](https://github.com/Sealos/flint/commit/2f355ce217944cacf272970ee427b780d50dd3ca))
* **app:** keep watching column in settings' cluster overrides ([#965](https://github.com/Sealos/flint/issues/965)) ([d518cf6](https://github.com/Sealos/flint/commit/d518cf65537d73099f9d9b48c69c3c0f2e79514b))
* **app:** keep watching for this session only ([#983](https://github.com/Sealos/flint/issues/983)) ([b6fab73](https://github.com/Sealos/flint/commit/b6fab730386d79e5703760a7dbe646694849e760))
* **app:** merged or grouped order for workload logs ([#992](https://github.com/Sealos/flint/issues/992)) ([94ecdf6](https://github.com/Sealos/flint/commit/94ecdf6a8d5fd7dce7fb7b8df976b95dfa1edfcd))
* **app:** one prompting sign-in at a time ([#959](https://github.com/Sealos/flint/issues/959)) ([17a33e4](https://github.com/Sealos/flint/commit/17a33e43aa3962631f1df3ce6c0bc2ed836e30a7)), closes [#922](https://github.com/Sealos/flint/issues/922)
* **app:** optional terminal-style keymap ([#973](https://github.com/Sealos/flint/issues/973)) ([23acf4a](https://github.com/Sealos/flint/commit/23acf4a635273da7316c5f9750220e13696b901c)), closes [#216](https://github.com/Sealos/flint/issues/216)
* **app:** pause, hold and resume a KEDA scaler ([#953](https://github.com/Sealos/flint/issues/953)) ([19de85b](https://github.com/Sealos/flint/commit/19de85b2b1b8f94e39f438509141c8bc837cbef1))
* **app:** pod picker for a workload's Shell and a key for the row menu ([#929](https://github.com/Sealos/flint/issues/929)) ([9eba2fc](https://github.com/Sealos/flint/commit/9eba2fc2f0bd6e1fa7d8766fbdeb439e48909d71))
* **app:** retry one pod's stream and read logs since a time from a workload log tab ([#966](https://github.com/Sealos/flint/issues/966)) ([5658ca3](https://github.com/Sealos/flint/commit/5658ca3d18f0216539b712676c46a80b58f5f3ea))
* **app:** show and warn when External Secrets manages a Secret ([#951](https://github.com/Sealos/flint/issues/951)) ([96267d1](https://github.com/Sealos/flint/commit/96267d1507f3095af13f4c64079b975addfc3e65))
* **app:** the sidebar shows the kinds in use ([#982](https://github.com/Sealos/flint/issues/982)) ([6331d74](https://github.com/Sealos/flint/commit/6331d74c0ab59497e06fe19b2b05ca8d99caf074))
* **app:** whole tabs in the dock strip, live-session badges and copy error on failed tabs ([#949](https://github.com/Sealos/flint/issues/949)) ([d3c152b](https://github.com/Sealos/flint/commit/d3c152bef3ca8d783d67008d00692caa61f12cff))
* **core:** external secrets model and health ([#952](https://github.com/Sealos/flint/issues/952)) ([275573f](https://github.com/Sealos/flint/commit/275573fa1a1e84217d5dfd1f81de9e9d75a4e9e1))
* **core:** one ranked problem list across clusters ([#894](https://github.com/Sealos/flint/issues/894)) ([dfeb5b0](https://github.com/Sealos/flint/commit/dfeb5b04738c733b95f185cc68ed349795d65925)), closes [#886](https://github.com/Sealos/flint/issues/886)
* **core:** queue unattended plugin runs with a 20 s deadline ([#932](https://github.com/Sealos/flint/issues/932)) ([a3ce221](https://github.com/Sealos/flint/commit/a3ce221c0f92298122ff5caf7fc7d71bbd581fef))
* **core:** reconnect port-forwards and flint mcp after a proxy change ([#876](https://github.com/Sealos/flint/issues/876)) ([66ac42b](https://github.com/Sealos/flint/commit/66ac42b27accb1d9c6f0205576a86c2031d447e0))
* **core:** report broken KEDA ScaledObjects as problems ([#964](https://github.com/Sealos/flint/issues/964)) ([26f3ad3](https://github.com/Sealos/flint/commit/26f3ad3d550a9e92a0a58ca9cf90d13a03981ace))
* **core:** report HPAs that cannot scale or sit at their maximum ([#954](https://github.com/Sealos/flint/issues/954)) ([5b0c315](https://github.com/Sealos/flint/commit/5b0c315f2c8894e8bc71dff6b2922b7d42a3d328))
* **core:** report Karpenter NodePool and NodeClaim problems ([#967](https://github.com/Sealos/flint/issues/967)) ([55265de](https://github.com/Sealos/flint/commit/55265de719b1205a03098d6b0b367cee66094550))
* hold an HPA's replicas and resume it ([#960](https://github.com/Sealos/flint/issues/960)) ([e3c9c44](https://github.com/Sealos/flint/commit/e3c9c44ec4de29c8fa4be2b4c3ce74d9f9a4087f))
* **logs:** pod stream state and a time range in log tabs ([#927](https://github.com/Sealos/flint/issues/927)) ([1bb01da](https://github.com/Sealos/flint/commit/1bb01da46cf3682fb2c217e73d370ec7f4302f79))
* one Ready column with status and rollout for replica workloads ([#991](https://github.com/Sealos/flint/issues/991)) ([44734d9](https://github.com/Sealos/flint/commit/44734d9fdfd96c09c1ed5645c21fccceb9f79d59))
* protect a node from Karpenter disruption ([#970](https://github.com/Sealos/flint/issues/970)) ([429f3d6](https://github.com/Sealos/flint/commit/429f3d65b680af3c3fb9288e5a75223ec69649dc))


### Bug Fixes

* **app:** any navigation cancels a pending problem click ([#917](https://github.com/Sealos/flint/issues/917)) ([d9c7a61](https://github.com/Sealos/flint/commit/d9c7a61ab333916d3a04366b8dd0f94908338958)), closes [#903](https://github.com/Sealos/flint/issues/903)
* **app:** discard at quit drops a typed proxy while an apply is running ([#889](https://github.com/Sealos/flint/issues/889)) ([e1be133](https://github.com/Sealos/flint/commit/e1be1334fac4269a39ecbdd1d3c8c5ee0ff082de))
* **app:** dock tab titles, plainer shell and log errors ([#916](https://github.com/Sealos/flint/issues/916)) ([efea821](https://github.com/Sealos/flint/commit/efea8211c7a6e0df2da009c1082552718e93c10c))
* **app:** fleet run dialogs say what each action waits for ([#896](https://github.com/Sealos/flint/issues/896)) ([863e215](https://github.com/Sealos/flint/commit/863e215589b11cd570f5841d44bca62ac610752c)), closes [#891](https://github.com/Sealos/flint/issues/891)
* **app:** one dock tab title pattern and plainer shell and log errors ([#981](https://github.com/Sealos/flint/issues/981)) ([46ae036](https://github.com/Sealos/flint/commit/46ae0363503c9f97c0d2fe82c6e185841b5428a3))
* **app:** pressing Escape leaves a Settings text field ([#893](https://github.com/Sealos/flint/issues/893)) ([7bcf8be](https://github.com/Sealos/flint/commit/7bcf8be8aa529d6a5e0f8aac8d17ef848c74b934)), closes [#890](https://github.com/Sealos/flint/issues/890)
* **app:** show the full kubeconfig path and a missing file in the sidebar ([#919](https://github.com/Sealos/flint/issues/919)) ([b4dffca](https://github.com/Sealos/flint/commit/b4dffcaa0ba542a67bfe03fe17e28ea42db2466f))
* **app:** start the one-time sign-in window at the click and disable Sign in after a route change ([#885](https://github.com/Sealos/flint/issues/885)) ([a2dc959](https://github.com/Sealos/flint/commit/a2dc9592bb5ef9d354e15f79c953ef1de5a13d49))
* **app:** the bare top strip of Home moves the window ([#985](https://github.com/Sealos/flint/issues/985)) ([b2a1590](https://github.com/Sealos/flint/commit/b2a1590fc5754a5ea6ab0fa76b16224397604919))
* **ci:** repair macOS doc links, the up_20 column check and the recovery test cleanup ([#883](https://github.com/Sealos/flint/issues/883)) ([66e0e10](https://github.com/Sealos/flint/commit/66e0e1011b731c3d180064eac0ccd33f8425d57d))
* **core:** judge OnDelete restarts, stale deadline conditions and apply sequencing in the fleet rollout wait ([#898](https://github.com/Sealos/flint/issues/898)) ([d9e2280](https://github.com/Sealos/flint/commit/d9e228051230b70e6cc87529ce661eaa1e36621b)), closes [#892](https://github.com/Sealos/flint/issues/892)
* **core:** keep api response bodies out of logs ([#956](https://github.com/Sealos/flint/issues/956)) ([a571570](https://github.com/Sealos/flint/commit/a571570bddb49ff4fd993eb7a714b2544d69cd78))
* **core:** keep reviewed apply metadata and let a cancel win over a failed rollout read ([#946](https://github.com/Sealos/flint/issues/946)) ([4fb8d11](https://github.com/Sealos/flint/commit/4fb8d116439a3b997ed0d9d06df6381ccc514375))
* **core:** keep watching for this session, queued actions and cap edge cases ([#1003](https://github.com/Sealos/flint/issues/1003)) ([9cbf168](https://github.com/Sealos/flint/commit/9cbf1683e561038ab6bc4b7b86bc5e7516ff99f0)), closes [#986](https://github.com/Sealos/flint/issues/986)
* **core:** reconnect a kept-watching forward on an unselected cluster after a proxy change ([#895](https://github.com/Sealos/flint/issues/895)) ([c6d17e1](https://github.com/Sealos/flint/commit/c6d17e194606561eb31a146ff4f7465deb9466b3))
* **core:** release stale nav prefs and unread snapshots, and cap namespace lanes ([#920](https://github.com/Sealos/flint/issues/920)) ([64c21cd](https://github.com/Sealos/flint/commit/64c21cd471fbcdd0253ae19f2c3baa2c6a856945))
* **core:** show a helm v4 release's chart, with read-only helm paths on kind ([#902](https://github.com/Sealos/flint/issues/902)) ([0eef129](https://github.com/Sealos/flint/commit/0eef129a9334c37d70ecac2ea06c16874d1f834d))
* **core:** tie fleet rollout waits to the generation each write stored ([#897](https://github.com/Sealos/flint/issues/897)) ([0ec5a56](https://github.com/Sealos/flint/commit/0ec5a569abb4b42a66b551de862826b188d6a75e))
* **mcp:** hide container env values, with scope and redaction e2e ([#907](https://github.com/Sealos/flint/issues/907)) ([d7e7323](https://github.com/Sealos/flint/commit/d7e7323d5815dfc1b989e3aa5565e2cc856ce816))
* name a missing exec plugin again and unbreak macos ci ([#989](https://github.com/Sealos/flint/issues/989)) ([0763c7f](https://github.com/Sealos/flint/commit/0763c7f246d54c1b62be9d8b8b4c8d8619bc0481))
* tell a non-executable exec plugin from a missing one ([#993](https://github.com/Sealos/flint/issues/993)) ([8471bbe](https://github.com/Sealos/flint/commit/8471bbe6e46ad1b8ed2f439b4e33a87047caa467))


### Performance

* **app:** skip column measuring when only the filter text changes ([#905](https://github.com/Sealos/flint/issues/905)) ([a8f0a8a](https://github.com/Sealos/flint/commit/a8f0a8a8ac48d03f00e31d1f9634fda462eefaca)), closes [#479](https://github.com/Sealos/flint/issues/479)
* **core:** bound log filter rebuilds and order memory ([#1004](https://github.com/Sealos/flint/issues/1004)) ([12c8a30](https://github.com/Sealos/flint/commit/12c8a3084d0fdbd37f0d788aee5659ac7e9b9fbe)), closes [#996](https://github.com/Sealos/flint/issues/996) [#997](https://github.com/Sealos/flint/issues/997) [#1001](https://github.com/Sealos/flint/issues/1001)
* **core:** review fleet preview members concurrently ([#958](https://github.com/Sealos/flint/issues/958)) ([40f0ec4](https://github.com/Sealos/flint/commit/40f0ec4087b31b89678c5f25b689e0cb27a3051b))

## [0.7.0](https://github.com/Sealos/flint/compare/v0.6.0...v0.7.0) (2026-11-26)


### Features

* **app:** add a disconnect action for a cluster ([#667](https://github.com/Sealos/flint/issues/667)) ([5dcdb46](https://github.com/Sealos/flint/commit/5dcdb4602883b80f8a0f99f3e92db88a519a44e3))
* **app:** add a Settings view with a save and revert draft ([#745](https://github.com/Sealos/flint/issues/745)) ([5ad1c29](https://github.com/Sealos/flint/commit/5ad1c290b5c714d2942f8c91b74c402cdc0bdad8))
* **app:** add CPU and memory columns for workload lists ([#822](https://github.com/Sealos/flint/issues/822)) ([2b1a3ca](https://github.com/Sealos/flint/commit/2b1a3ca117fb4956aafa734339dcd5e991dbc301))
* **app:** add File, Cluster and Resource menus ([#808](https://github.com/Sealos/flint/issues/808)) ([449edd4](https://github.com/Sealos/flint/commit/449edd4c57e8257fac7f092eb6fc82601cda4bc8))
* **app:** add go forward, recent objects in the switcher and a wrapping palette footer ([#853](https://github.com/Sealos/flint/issues/853)) ([54ec368](https://github.com/Sealos/flint/commit/54ec368600a3e10922556ac155d222829964b20f))
* **app:** apply a proxy from Settings with hot reconnect ([#856](https://github.com/Sealos/flint/issues/856)) ([a5a92b3](https://github.com/Sealos/flint/commit/a5a92b36f38b4f609f0defefe53639b946721184))
* **app:** apply YAML and delete across a cluster set ([#750](https://github.com/Sealos/flint/issues/750)) ([1119477](https://github.com/Sealos/flint/commit/11194775b790b12a81a9f9fa2a2e6d2d5ca79f25))
* **app:** configurable metrics history length, default 6 h, with per-cluster override ([#820](https://github.com/Sealos/flint/issues/820)) ([d37fee5](https://github.com/Sealos/flint/commit/d37fee5852c56b81b37db5f8a5a59e017ceecd1c))
* **app:** edit Secrets without writing masked values back ([#749](https://github.com/Sealos/flint/issues/749)) ([18fd920](https://github.com/Sealos/flint/commit/18fd92005543627271eb9a4add3c2b1bc50f24cd))
* **app:** edit status on kinds without a status subresource ([#791](https://github.com/Sealos/flint/issues/791)) ([e08d640](https://github.com/Sealos/flint/commit/e08d6400c4a2cb65e751f49978c423603eb35149))
* **app:** fleet home screen on launch ([#830](https://github.com/Sealos/flint/issues/830)) ([a429483](https://github.com/Sealos/flint/commit/a4294837cdf62f20768e9bc4f445600083683d4e))
* **app:** keep the highlighted entry of a row menu when a live update rebuilds it ([#817](https://github.com/Sealos/flint/issues/817)) ([e50594c](https://github.com/Sealos/flint/commit/e50594ca1fb0f20b28bc5fd6c4a7e33998ec87bb))
* **app:** log buffer, path and local-protection settings in Settings ([#783](https://github.com/Sealos/flint/issues/783)) ([dffe4e1](https://github.com/Sealos/flint/commit/dffe4e17dcbd4d34e74f7f64d81e87876ccf2d09))
* **app:** min-max band sparkline with hover readout on metric tiles ([#803](https://github.com/Sealos/flint/issues/803)) ([d3e8b07](https://github.com/Sealos/flint/commit/d3e8b07db05751f008435fa86cc169444dfb7990))
* **app:** node request tick and workload rings in the detail pane ([#824](https://github.com/Sealos/flint/issues/824)) ([76010bf](https://github.com/Sealos/flint/commit/76010bfe98c2e6909335e16c1972ffa16bd2751f))
* **app:** open settings as a modal over the main window ([#859](https://github.com/Sealos/flint/issues/859)) ([85f2ae2](https://github.com/Sealos/flint/commit/85f2ae2ced69f3a8d315b3fd8ce10f2bb00505b8))
* **app:** rebuild the menu bar only when its model changed ([#839](https://github.com/Sealos/flint/issues/839)) ([330ec86](https://github.com/Sealos/flint/commit/330ec868e3cb2e0c0bbedcec9f0b2b3407daf892))
* **app:** run a fleet action across a cluster set's members ([#719](https://github.com/Sealos/flint/issues/719)) ([bd57cfd](https://github.com/Sealos/flint/commit/bd57cfdc66676f7f98b15e93c2f2bdf3eb557347))
* **app:** show a success notice after a write action ([#790](https://github.com/Sealos/flint/issues/790)) ([e71fb16](https://github.com/Sealos/flint/commit/e71fb1666182dba756b840c3d70c39b78d8fdb28)), closes [#770](https://github.com/Sealos/flint/issues/770)
* **app:** show deployment rollouts in the overview's recent activity ([#720](https://github.com/Sealos/flint/issues/720)) ([21fc556](https://github.com/Sealos/flint/commit/21fc5566dd68e01ad1b8abc602ea1257f830e7c7))
* **app:** show drain progress per pod and name the blocking budget ([#747](https://github.com/Sealos/flint/issues/747)) ([df5d89c](https://github.com/Sealos/flint/commit/df5d89c4b605fa94b6bf39f63dabbfa2b410fc82))
* **app:** sign a set member in once from the set view ([#826](https://github.com/Sealos/flint/issues/826)) ([60669b2](https://github.com/Sealos/flint/commit/60669b2492d7760e5cb1233a50a64f65238641e4)), closes [#819](https://github.com/Sealos/flint/issues/819)
* **app:** sign a watched cluster in once from its fleet home card ([#875](https://github.com/Sealos/flint/issues/875)) ([857d9a1](https://github.com/Sealos/flint/commit/857d9a1f2b34d9daa8576a14942595b0e210a9ee))
* **app:** start numeric column sorts descending and add direct sort actions ([#840](https://github.com/Sealos/flint/issues/840)) ([063e3a1](https://github.com/Sealos/flint/commit/063e3a1c5b90b2e23452720789cc0bc448e2abd9))
* **app:** threshold settings and cluster override table in Settings ([#784](https://github.com/Sealos/flint/issues/784)) ([3d4d572](https://github.com/Sealos/flint/commit/3d4d572ddb7f9aabe2566aff9a2d397d78a372a8))
* **app:** usage bars against request and limit in pod and node lists ([#815](https://github.com/Sealos/flint/issues/815)) ([7fee43b](https://github.com/Sealos/flint/commit/7fee43b492a1bfe8862d640d09ce483f6e67327c))
* **app:** usage rings against request and limit in the detail pane ([#807](https://github.com/Sealos/flint/issues/807)) ([e59dc9f](https://github.com/Sealos/flint/commit/e59dc9fbabc800b662a1826782cba4f9895e8b52))
* **app:** warn before quit or close window stops running port forwards ([#718](https://github.com/Sealos/flint/issues/718)) ([b23d984](https://github.com/Sealos/flint/commit/b23d984ff3834cc177aeac98f0078c3eb5d348be)), closes [#701](https://github.com/Sealos/flint/issues/701)
* **core:** apply a new proxy setting and reconnect every cluster without a restart ([#789](https://github.com/Sealos/flint/issues/789)) ([94d74be](https://github.com/Sealos/flint/commit/94d74be4fc30d87af62a7d2b9a4223eceea4b6d4))
* **core:** bind background sign-in consent to the plugin binary ([#722](https://github.com/Sealos/flint/issues/722)) ([c18789a](https://github.com/Sealos/flint/commit/c18789a918e41b940c26a18e7b590e04c3b1dfa9))
* **core:** connect through socks5 and socks5h proxies ([#727](https://github.com/Sealos/flint/issues/727)) ([dc92a1e](https://github.com/Sealos/flint/commit/dc92a1e700969ffd2dae9c9d52b6f83d14b82c46))
* **core:** count a pod as a problem after five minutes Pending ([#738](https://github.com/Sealos/flint/issues/738)) ([5f0b478](https://github.com/Sealos/flint/commit/5f0b478e25d9f9bf85152f1f303da9053b2f5cc8))
* **core:** fleet actions wait for each cluster's rollout before the next ([#874](https://github.com/Sealos/flint/issues/874)) ([2e5f3e4](https://github.com/Sealos/flint/commit/2e5f3e4753575c60ac62376e3bd10dbc698a0e22))
* **core:** hand a kept cluster's warm feed over when it becomes active ([#709](https://github.com/Sealos/flint/issues/709)) ([aa9f9ee](https://github.com/Sealos/flint/commit/aa9f9ee86108747b676294df32fb2b3ece664440))
* **core:** proxy setting in settings.toml for cluster connections ([#708](https://github.com/Sealos/flint/issues/708)) ([544c818](https://github.com/Sealos/flint/commit/544c81845e8a8dc27bb2707e05d5635affa10fd2))
* **core:** read pod requests, limits, node and owner for the lists ([#809](https://github.com/Sealos/flint/issues/809)) ([72e5c1a](https://github.com/Sealos/flint/commit/72e5c1adf79bb53b52dc528ac8a48c9da2d5bba9))
* **core:** run helm on plugin sign-in clusters under background consent ([#710](https://github.com/Sealos/flint/issues/710)) ([b3f9c73](https://github.com/Sealos/flint/commit/b3f9c73f20fa9f0422e50989a3bd3b1325fe1a5a))
* **core:** scale custom resources that declare a scale subresource ([#748](https://github.com/Sealos/flint/issues/748)) ([50bc231](https://github.com/Sealos/flint/commit/50bc2310e42e15be258e4c7dbf9787fe16f664bf))
* **core:** warm lists across switches and problem detection for On-view clusters ([#732](https://github.com/Sealos/flint/issues/732)) ([f5cd9aa](https://github.com/Sealos/flint/commit/f5cd9aa4a1c8ebd3095f9f68ad50564b5b0a7f70)), closes [#702](https://github.com/Sealos/flint/issues/702) [#715](https://github.com/Sealos/flint/issues/715) [#731](https://github.com/Sealos/flint/issues/731)


### Bug Fixes

* **app:** ask once each when leaving an unsaved set, and drag from set and held-edit tops ([#843](https://github.com/Sealos/flint/issues/843)) ([fe75b93](https://github.com/Sealos/flint/commit/fe75b93ff275b91f7b14d276e881b7e4c875425e))
* **app:** bind a YAML apply to the connection its review started on ([#686](https://github.com/Sealos/flint/issues/686)) ([32d8182](https://github.com/Sealos/flint/commit/32d81825dbb353f050de6cda959074e104dbbb5d))
* **app:** cluster set UI fixes: leaving, saving, namespace filter, saved list ([#788](https://github.com/Sealos/flint/issues/788)) ([19f0011](https://github.com/Sealos/flint/commit/19f00118529eca715d9b129dbe8ee80de2d11ff8))
* **app:** correct Settings copy and ask about an unapplied proxy at quit ([#869](https://github.com/Sealos/flint/issues/869)) ([3b9876b](https://github.com/Sealos/flint/commit/3b9876bcc5426e1a1ce78ec2177dcd4223ae2b9f))
* **app:** delay tooltips, cap their width and shorten kubeconfig paths ([#802](https://github.com/Sealos/flint/issues/802)) ([296061b](https://github.com/Sealos/flint/commit/296061b639f17022282d72c7ce5557d46b13f87c))
* **app:** drop the removed not-watched card state from the set dashboard state ([#764](https://github.com/Sealos/flint/issues/764)) ([385e598](https://github.com/Sealos/flint/commit/385e59813aa94b03f98ae857c49a9659acf0e7ca))
* **app:** drop usage columns before age and restarts in a narrow list ([#870](https://github.com/Sealos/flint/issues/870)) ([11c848d](https://github.com/Sealos/flint/commit/11c848d2b0e0cba8d96ab374c73826dd9b73e065))
* **app:** give a cluster set a header and keep header controls in place ([#811](https://github.com/Sealos/flint/issues/811)) ([2e1a29e](https://github.com/Sealos/flint/commit/2e1a29e37f7588bd6048d14b4b6f420f21ee7429))
* **app:** keep combined list column widths steady when a set view opens ([#864](https://github.com/Sealos/flint/issues/864)) ([bc6c098](https://github.com/Sealos/flint/commit/bc6c098dc23bb7bbb2d4a3a31534d40014c405d0))
* **app:** keep list clicks reliable and say why a click was refused ([#787](https://github.com/Sealos/flint/issues/787)) ([40f0bf3](https://github.com/Sealos/flint/commit/40f0bf3b255bf43f9bd9c2b5aca194969838e3a5))
* **app:** keep list column widths steady when a view opens ([#860](https://github.com/Sealos/flint/issues/860)) ([ced4efd](https://github.com/Sealos/flint/commit/ced4efdbd3f085d5cec5d16b2712da87385a535e))
* **app:** keep names and addresses readable beside the detail pane and in narrow windows ([#816](https://github.com/Sealos/flint/issues/816)) ([9ec2133](https://github.com/Sealos/flint/commit/9ec2133f5e97ad8dead59bed0af4064c3aa5bc4a))
* **app:** keep the overview still after the check and centre dialogs ([#786](https://github.com/Sealos/flint/issues/786)) ([46c52e1](https://github.com/Sealos/flint/commit/46c52e18e271bf70040431be3e650273fd993daf))
* **app:** keep usage columns in narrow lists and fix four macOS app e2e tests ([#868](https://github.com/Sealos/flint/issues/868)) ([1672327](https://github.com/Sealos/flint/commit/1672327afca0b0601b1f9fef1ce051b04b722060))
* **app:** keep window drag and resize handles off controls and content ([#827](https://github.com/Sealos/flint/issues/827)) ([5ef08e9](https://github.com/Sealos/flint/commit/5ef08e99a690a81a3b51bdd45c9faa06044e9b1c))
* **app:** list the selected object's actions first and match palette searches by word ([#793](https://github.com/Sealos/flint/issues/793)) ([f7397f4](https://github.com/Sealos/flint/commit/f7397f4977ee44bcf360f685e537ac4e647c858e))
* **app:** mark open-set clusters in the sidebar and combine Cmd-click with the active cluster ([#804](https://github.com/Sealos/flint/issues/804)) ([e7b14a1](https://github.com/Sealos/flint/commit/e7b14a162616e51d2e46a1aa89805e4dbfa233cf)), closes [#768](https://github.com/Sealos/flint/issues/768) [#761](https://github.com/Sealos/flint/issues/761)
* **app:** navigation history follow-ups ([#865](https://github.com/Sealos/flint/issues/865)) ([c1e8731](https://github.com/Sealos/flint/commit/c1e8731020cdb72bbe31b0b2c6afbdcf4b0d4004))
* **app:** one quiet place for signed-out members in a cluster set ([#823](https://github.com/Sealos/flint/issues/823)) ([0ca921f](https://github.com/Sealos/flint/commit/0ca921ff849aea79409e0579847cd2d946156086))
* **app:** one usage tone map, one amount format, keyboard-reachable card links ([#867](https://github.com/Sealos/flint/issues/867)) ([0b83913](https://github.com/Sealos/flint/commit/0b8391308c1141476a27c6defbf0de9eaedfd66b))
* **app:** place navigation tooltips beside their row ([#855](https://github.com/Sealos/flint/issues/855)) ([e45d6db](https://github.com/Sealos/flint/commit/e45d6db38329949c342e7c22c83e097eaf8b3ebb)), closes [#776](https://github.com/Sealos/flint/issues/776)
* **app:** show a chevron on detail buttons that open a container menu ([#825](https://github.com/Sealos/flint/issues/825)) ([029b240](https://github.com/Sealos/flint/commit/029b240498e44ffcd7c44898d76029836e4a9134)), closes [#771](https://github.com/Sealos/flint/issues/771)
* **app:** show each set member's own CPU and memory, or why they are missing ([#792](https://github.com/Sealos/flint/issues/792)) ([e193c31](https://github.com/Sealos/flint/commit/e193c3178ee1f93940ee892bf23be35bec4ea065))
* **app:** show Shell disabled on paused set rows ([#724](https://github.com/Sealos/flint/issues/724)) ([b8fda92](https://github.com/Sealos/flint/commit/b8fda92c73dcd761768875da9c3269ee96f7c202))
* **core:** ask again before turning protection off after any settings file edit ([#862](https://github.com/Sealos/flint/issues/862)) ([0f9f74e](https://github.com/Sealos/flint/commit/0f9f74ed31652dd40c29dc111b9293deb0de5e42))
* **core:** bind detail pane access checks to the slot and definition shown ([#736](https://github.com/Sealos/flint/issues/736)) ([0c1ad1e](https://github.com/Sealos/flint/commit/0c1ad1e6b06314216a0f593d067555b2e84a9239))
* **core:** keep a watched cluster's CPU and memory history across feed hand-offs ([#810](https://github.com/Sealos/flint/issues/810)) ([3ff92bc](https://github.com/Sealos/flint/commit/3ff92bcbfc7f09701b76451bf445612e3be0f65e))
* **core:** make every queue into the core unbounded by type ([#733](https://github.com/Sealos/flint/issues/733)) ([4fb19cd](https://github.com/Sealos/flint/commit/4fb19cd3416af820cccd736780e966ab1c296dad))
* **core:** proxy follow-ups after SOCKS5 support ([#734](https://github.com/Sealos/flint/issues/734)) ([bc84100](https://github.com/Sealos/flint/commit/bc84100de9482da1442e7418a192acc4566916f2)), closes [#728](https://github.com/Sealos/flint/issues/728)
* **core:** refuse a proxy apply over a saved proxy changed on disk ([#863](https://github.com/Sealos/flint/issues/863)) ([38ff416](https://github.com/Sealos/flint/commit/38ff416b8ab8d62146f3d57358e6e33a4a448273)), closes [#857](https://github.com/Sealos/flint/issues/857)
* **core:** reload the activity log when its key file changes ([#850](https://github.com/Sealos/flint/issues/850)) ([f528d77](https://github.com/Sealos/flint/commit/f528d77c3bd153b0b0fc266a88d7b42ac376e5b9))
* **core:** show why a helm release failed and hold its plugin like keep watching ([#725](https://github.com/Sealos/flint/issues/725)) ([8b907a4](https://github.com/Sealos/flint/commit/8b907a494afbdb424b2e8dc526b3ba8dddc6e6eb))
* **deps:** bump kube to 5.2.0 ([#852](https://github.com/Sealos/flint/issues/852)) ([d0a6cf7](https://github.com/Sealos/flint/commit/d0a6cf76272b94b7633b5c355b857a23bdf0251c))
* helm view proxy, pending releases and entry point ([#689](https://github.com/Sealos/flint/issues/689)) ([4e21b62](https://github.com/Sealos/flint/commit/4e21b62b327fb2443b8fa1bacc173a064379b6d7))
* v0.6 review leftovers (port-forward half-close, wording, telemetry churn) ([#693](https://github.com/Sealos/flint/issues/693)) ([c8174f5](https://github.com/Sealos/flint/commit/c8174f56e4f905e01d1936e9ee21c353f90aa3b3))


### Performance

* **app:** add up workload usage totals off the UI thread ([#861](https://github.com/Sealos/flint/issues/861)) ([b739742](https://github.com/Sealos/flint/commit/b739742cb7b04f599235baf651c940de24ab118b)), closes [#836](https://github.com/Sealos/flint/issues/836)
* **core:** skip unchanged discovery on kept clusters and back off ([#690](https://github.com/Sealos/flint/issues/690)) ([0e07680](https://github.com/Sealos/flint/commit/0e0768041d713b05d44fb33ad314132b2af965d8))

## [0.6.0](https://github.com/Sealos/flint/compare/v0.5.0...v0.6.0) (2026-11-24)


### Features

* **app:** add a dashboard for a cluster set ([#662](https://github.com/Sealos/flint/issues/662)) ([c92559d](https://github.com/Sealos/flint/commit/c92559d22ecb4bb4bd26ac92601ac6556f2a9d1c))
* **app:** add a problems only filter to lists ([#672](https://github.com/Sealos/flint/issues/672)) ([4188999](https://github.com/Sealos/flint/commit/4188999769fe69fa9c2c2ef292a0426bce6147fe))
* **app:** add standard undo, window, services and help menu items ([#534](https://github.com/Sealos/flint/issues/534)) ([2f66096](https://github.com/Sealos/flint/commit/2f6609669ce8ab068383b8eb2f5217c312d49d74))
* **app:** add the port-forward panel ([#671](https://github.com/Sealos/flint/issues/671)) ([e942aed](https://github.com/Sealos/flint/commit/e942aedc308e5ce247e6e33d8e18a5db5add0e4c))
* **app:** ask before discarding an unapplied YAML edit ([#658](https://github.com/Sealos/flint/issues/658)) ([b497c4b](https://github.com/Sealos/flint/commit/b497c4b78e738440ffd1b4bad268cdba124dec60))
* **app:** blend the macos title bar into the window ([#622](https://github.com/Sealos/flint/issues/622)) ([0ed444a](https://github.com/Sealos/flint/commit/0ed444ac4d64ec52f483cc9d5be291cf86d26686))
* **app:** disable actions the cluster's RBAC forbids ([#655](https://github.com/Sealos/flint/issues/655)) ([e3e0a11](https://github.com/Sealos/flint/commit/e3e0a1143024f8b3bbdf5ec0dcffb62fc55ceac0))
* **app:** keep watching clusters in the background ([#653](https://github.com/Sealos/flint/issues/653)) ([657d574](https://github.com/Sealos/flint/commit/657d574afb872fe8481e4fbbb8acd2487be86af7)), closes [#101](https://github.com/Sealos/flint/issues/101)
* **app:** make access mode and scope clear in the header ([#614](https://github.com/Sealos/flint/issues/614)) ([52d807a](https://github.com/Sealos/flint/commit/52d807a99a3c122cb6e10e73b13f9fe5e5820139))
* **app:** notify about problems across clusters ([#645](https://github.com/Sealos/flint/issues/645)) ([2172951](https://github.com/Sealos/flint/commit/2172951fdc0251ea014a744023e4d6e104e55898))
* **app:** offer background sign-in on a set member that needs it ([#681](https://github.com/Sealos/flint/issues/681)) ([505356f](https://github.com/Sealos/flint/commit/505356fe6ea804511f634f5d2e9e77ebdec5b15c))
* **app:** open a cluster on its overview ([#661](https://github.com/Sealos/flint/issues/661)) ([fc17700](https://github.com/Sealos/flint/commit/fc177008fbdeb8c1bc6f9fc221c78a12ffb7923d))
* **app:** open and investigate a cluster from its alerts ([#648](https://github.com/Sealos/flint/issues/648)) ([b5ce828](https://github.com/Sealos/flint/commit/b5ce828d060bbcbd89689b30c8ad8a62604d5ab5)), closes [#210](https://github.com/Sealos/flint/issues/210)
* **app:** open several clusters as a set in a combined list ([#631](https://github.com/Sealos/flint/issues/631)) ([92b0f9c](https://github.com/Sealos/flint/commit/92b0f9c0492b50078384f1a645bca0c4489576da))
* **app:** open the cluster overview from the navigation ([#633](https://github.com/Sealos/flint/issues/633)) ([78d57bf](https://github.com/Sealos/flint/commit/78d57bf5986b832a0f47cfdd70d37410e66f97df))
* **app:** open the cross-cluster compare view from an object ([#644](https://github.com/Sealos/flint/issues/644)) ([185ae83](https://github.com/Sealos/flint/commit/185ae83fc86c207c635948da28d5c217d7345472)), closes [#449](https://github.com/Sealos/flint/issues/449)
* **app:** rename and delete cluster sets ([#646](https://github.com/Sealos/flint/issues/646)) ([10eba68](https://github.com/Sealos/flint/commit/10eba68f22017a5e68c9a9d68b170dad4c580205)), closes [#219](https://github.com/Sealos/flint/issues/219)
* **app:** retry a failed connection and show its progress ([#650](https://github.com/Sealos/flint/issues/650)) ([c37ffe1](https://github.com/Sealos/flint/commit/c37ffe1669de73d30270c19dbfe429cd05feef37)), closes [#425](https://github.com/Sealos/flint/issues/425)
* **app:** show CPU and memory usage in pod and node views ([#665](https://github.com/Sealos/flint/issues/665)) ([bca5271](https://github.com/Sealos/flint/commit/bca5271536bf4af54f2d1277a2602f76531d5b74))
* **app:** show every kind a cluster set serves ([#649](https://github.com/Sealos/flint/issues/649)) ([006f10f](https://github.com/Sealos/flint/commit/006f10f3ef491169b21333f89aab2240277f022f))
* **app:** show Helm releases read-only ([#670](https://github.com/Sealos/flint/issues/670)) ([e616a71](https://github.com/Sealos/flint/commit/e616a713a381f268d0b863feb79f90c382aff6df))
* **app:** show problems and capacity on the cluster overview ([#652](https://github.com/Sealos/flint/issues/652)) ([7b516ee](https://github.com/Sealos/flint/commit/7b516ee4e952090d55201c44992aa5f11d284e07)), closes [#101](https://github.com/Sealos/flint/issues/101)
* **app:** show setup steps in the empty activity view ([#602](https://github.com/Sealos/flint/issues/602)) ([a9475cb](https://github.com/Sealos/flint/commit/a9475cb4c279f10335e4d90b36c6d619a9e92d4c))
* **app:** show when writes are paused ([#625](https://github.com/Sealos/flint/issues/625)) ([8e62ac0](https://github.com/Sealos/flint/commit/8e62ac09f1c9cd415a5bcdf5ecd936fe78b35a69))
* **core:** connect to clusters through an HTTP CONNECT proxy ([#668](https://github.com/Sealos/flint/issues/668)) ([5975690](https://github.com/Sealos/flint/commit/597569027e01be5de3ad9001c5223a4bd6f118f0))
* **core:** keep watches for set members and abort superseded attempts ([#587](https://github.com/Sealos/flint/issues/587)) ([0a1c491](https://github.com/Sealos/flint/commit/0a1c491b43a7cd885bc8c55a54c63dd3bec3bf49)), closes [#445](https://github.com/Sealos/flint/issues/445)
* **logs:** add a regex toggle to log search and filtering ([#630](https://github.com/Sealos/flint/issues/630)) ([2cc786f](https://github.com/Sealos/flint/commit/2cc786fad3ad4b32bc33936984a9dc0cdc8317db))
* **logs:** finish regex search and log filtering ([#666](https://github.com/Sealos/flint/issues/666)) ([0eaeba5](https://github.com/Sealos/flint/commit/0eaeba55cf8f982f3c26e7f5d8eb829c1a4cbb98))


### Bug Fixes

* **app:** alert on kept-watching clusters before they are selected ([#660](https://github.com/Sealos/flint/issues/660)) ([7dcd08e](https://github.com/Sealos/flint/commit/7dcd08e64459a53b395ed930b2bd20390653d4f0))
* **app:** clarify cluster names, changed urls and unavailable actions ([#664](https://github.com/Sealos/flint/issues/664)) ([386d3a8](https://github.com/Sealos/flint/commit/386d3a89d6989336f3f27264b8260af70c8d7bb5))
* **app:** close a confirmation when its cluster changes ([#676](https://github.com/Sealos/flint/issues/676)) ([95cf848](https://github.com/Sealos/flint/commit/95cf848ea3cc873d4c3ed6d776758ed110b9c556))
* **app:** keep focus on the editor after a dialog closes ([#643](https://github.com/Sealos/flint/issues/643)) ([a5ad98e](https://github.com/Sealos/flint/commit/a5ad98ecff812ac9d6868ab0130102d6ae3dbc52))
* **app:** keep Previous Logs disabled when a pod's logs cannot be read ([#637](https://github.com/Sealos/flint/issues/637)) ([22bcda3](https://github.com/Sealos/flint/commit/22bcda3ce047813990027434c3d7060a8f34d43b))
* **app:** keep similar cluster names distinct everywhere ([#607](https://github.com/Sealos/flint/issues/607)) ([e7f04ef](https://github.com/Sealos/flint/commit/e7f04efa72f9a135868e1f8007b1b84ca6f882be))
* **app:** keep the last list visible while reconnecting ([#609](https://github.com/Sealos/flint/issues/609)) ([38406ac](https://github.com/Sealos/flint/commit/38406ac5fd76c27222d93877d2e4705250b9ac55))
* **app:** make broader ai access an explicit choice ([#606](https://github.com/Sealos/flint/issues/606)) ([3afb59d](https://github.com/Sealos/flint/commit/3afb59d2479589ba1bbb31beeb447eb4a28cca1b))
* **app:** open a cluster set without its unavailable members ([#659](https://github.com/Sealos/flint/issues/659)) ([4277b28](https://github.com/Sealos/flint/commit/4277b2854a254b0e1c09f624a60330c2d47be81d))
* **app:** say when the namespace button covers a limited list ([#623](https://github.com/Sealos/flint/issues/623)) ([f07bf00](https://github.com/Sealos/flint/commit/f07bf00ab18c259d77567d5e9e21abbfd621da60))
* **app:** show only the server origin in notices and dialogs ([#684](https://github.com/Sealos/flint/issues/684)) ([2f3bcec](https://github.com/Sealos/flint/commit/2f3bceca642b7a33f58b6cd523ab05dc324be596))
* **app:** show which fields a reloaded edit would change back ([#632](https://github.com/Sealos/flint/issues/632)) ([7765fad](https://github.com/Sealos/flint/commit/7765fadb17b17c07545b4137cf53f72dd3313fc0))
* **app:** stream saved logs to the file ([#674](https://github.com/Sealos/flint/issues/674)) ([dd1288f](https://github.com/Sealos/flint/commit/dd1288ff74f11e221cbcd8ad09723dd995c48075))
* **app:** tell similar cluster names apart in the remaining places ([#619](https://github.com/Sealos/flint/issues/619)) ([28edd6b](https://github.com/Sealos/flint/commit/28edd6b8acb7f7454a3b833260b208af62335bec))
* **core:** bound terminal escape payloads and combining marks ([#641](https://github.com/Sealos/flint/issues/641)) ([6465e33](https://github.com/Sealos/flint/commit/6465e333bfc4a7ac99cfa60665d31636ba0d4b4d))
* **core:** cap the lines held during a log reconnect ([#640](https://github.com/Sealos/flint/issues/640)) ([d026536](https://github.com/Sealos/flint/commit/d026536cf91228308aacf27b888f4a1e4d1da660))
* **core:** connect consented exec-plugin set members in the background ([#680](https://github.com/Sealos/flint/issues/680)) ([30e7819](https://github.com/Sealos/flint/commit/30e7819728deede489a6650b0fcc3e1d577393b2))
* **core:** follow a kubeconfig link that moves to another folder ([#597](https://github.com/Sealos/flint/issues/597)) ([792118d](https://github.com/Sealos/flint/commit/792118d34ceb5651dba93b2a361549bfb45e482c))
* **core:** keep agent error text within its cap ([#601](https://github.com/Sealos/flint/issues/601)) ([596b3cf](https://github.com/Sealos/flint/commit/596b3cfb6fa2a02112bbdccdc7c2ffbc093f5839))
* **core:** refuse unsafe names before building API URLs ([#683](https://github.com/Sealos/flint/issues/683)) ([c1ea6a1](https://github.com/Sealos/flint/commit/c1ea6a152ba8031b0706086ffc06f994ca4fb99d))
* **core:** serialize settings saves across processes ([#604](https://github.com/Sealos/flint/issues/604)) ([bf7dd74](https://github.com/Sealos/flint/commit/bf7dd7426b634a0765948e0fd5f61463e178a112))
* **mcp:** keep a context's connection stable while a kubeconfig file is unreadable ([#608](https://github.com/Sealos/flint/issues/608)) ([1b57df5](https://github.com/Sealos/flint/commit/1b57df558ac2279f69647e132700592725850416))
* **mcp:** release cached clients for removed contexts ([#642](https://github.com/Sealos/flint/issues/642)) ([82b3af7](https://github.com/Sealos/flint/commit/82b3af7bcd2fb79a980b0c59259a4003ae6e423d))
* **mcp:** wait for a confirmed cluster definition before connecting ([#624](https://github.com/Sealos/flint/issues/624)) ([0779fc6](https://github.com/Sealos/flint/commit/0779fc6a8a860ecabbac7dbf74db48a6375927c3))

## [0.5.0](https://github.com/Sealos/flint/compare/v0.4.0...v0.5.0) (2026-11-22)


### Features

* **app:** add cluster colour tags pinned to the server ([#544](https://github.com/Sealos/flint/issues/544)) ([bcca9f4](https://github.com/Sealos/flint/commit/bcca9f422a3a8c62276cf8752c1459bc9e2752ee))
* **app:** disable actions the cluster's rbac forbids ([#539](https://github.com/Sealos/flint/issues/539)) ([8130066](https://github.com/Sealos/flint/commit/8130066dd4a259fc9890cb138ff51c50f09e2cd5))
* **app:** open the selected list row with enter ([#543](https://github.com/Sealos/flint/issues/543)) ([19a936d](https://github.com/Sealos/flint/commit/19a936dbd62db4804663479d938e2ae55f91564e))
* **app:** show and filter gitops-managed objects in lists ([#520](https://github.com/Sealos/flint/issues/520)) ([4f896bc](https://github.com/Sealos/flint/commit/4f896bc2b98801b61993c6ab0a97f989b49d7143))
* **core:** add a credential policy seam that allows by default ([#552](https://github.com/Sealos/flint/issues/552)) ([6dd3faf](https://github.com/Sealos/flint/commit/6dd3fafff4d8c8ba16001a15aa6d97164c550b95)), closes [#445](https://github.com/Sealos/flint/issues/445)
* **core:** add a worst-first attention rank for problem counts ([#575](https://github.com/Sealos/flint/issues/575)) ([b9c5075](https://github.com/Sealos/flint/commit/b9c507539dc59324b70ca3a8472c58c65cb2ffbb))
* **core:** add pure connection state model and scheduler ([#551](https://github.com/Sealos/flint/issues/551)) ([7ac395f](https://github.com/Sealos/flint/commit/7ac395f2b301ddbc7362e36a32dcd43eb41a2a53))
* **core:** add typed dashboard thresholds ([#548](https://github.com/Sealos/flint/issues/548)) ([d5201ba](https://github.com/Sealos/flint/commit/d5201ba2a447056b8b901d3d2218110acd980560))
* **core:** carry the owning workload on a problem ([#563](https://github.com/Sealos/flint/issues/563)) ([5730739](https://github.com/Sealos/flint/commit/573073945add9550d7d8f85ec4f9474a0cd77fab))
* **core:** classify crash loops, oom kills, not-ready nodes and failed jobs ([#545](https://github.com/Sealos/flint/issues/545)) ([620d930](https://github.com/Sealos/flint/commit/620d93044a5b7d61fb7a1bde82e66baa2aa68e4f))
* **core:** classify image pull failures and short workloads ([#549](https://github.com/Sealos/flint/issues/549)) ([00b50b7](https://github.com/Sealos/flint/commit/00b50b772673eec6f73fa53ef9fa482d898e48a2))
* **core:** decide alerts from problem snapshots ([#550](https://github.com/Sealos/flint/issues/550)) ([fa9b2be](https://github.com/Sealos/flint/commit/fa9b2be3164766f1d1f58213b2934e7520eb9f7f))
* **core:** read pod and node metrics from metrics-server ([#537](https://github.com/Sealos/flint/issues/537)) ([c1b3ef2](https://github.com/Sealos/flint/commit/c1b3ef2c4ccf8c1c93942fc71809120354f39317))
* **core:** summarise problems for the cluster dashboard ([#562](https://github.com/Sealos/flint/issues/562)) ([7573abe](https://github.com/Sealos/flint/commit/7573abe967c0979533b6ed578fa7ae10ecf2f86f))
* **logs:** add regex search to the core matcher ([#565](https://github.com/Sealos/flint/issues/565)) ([da7ca31](https://github.com/Sealos/flint/commit/da7ca31feee4c486b4c4e2d28fc9130b606a485f))


### Bug Fixes

* **app:** give lock and ai exposure controls accessible names ([#527](https://github.com/Sealos/flint/issues/527)) ([48cdd9f](https://github.com/Sealos/flint/commit/48cdd9f35398d3c74367a6673f6f2db1f2171a5a))
* **app:** keep every target line visible in write confirmations ([#546](https://github.com/Sealos/flint/issues/546)) ([189f9fc](https://github.com/Sealos/flint/commit/189f9fc0908df4a6d02bef7ca57050e756d606fb))
* **app:** keep more of the list visible beside the dock ([#533](https://github.com/Sealos/flint/issues/533)) ([5ead177](https://github.com/Sealos/flint/commit/5ead17732d107732df63ef968aff2ecfcbb6c4f0))
* **app:** keep the cluster in the breadcrumb at narrow widths ([#525](https://github.com/Sealos/flint/issues/525)) ([eb02f8c](https://github.com/Sealos/flint/commit/eb02f8c2cac08a5ae57eba36b492a75a188c8eeb))
* **app:** keep the cluster row's reconnecting status precise ([#538](https://github.com/Sealos/flint/issues/538)) ([3e18a07](https://github.com/Sealos/flint/commit/3e18a074331a02d9def3068be5faf990bbcb04a4))
* **app:** keep the dock tab list inside the window and its highlight in view ([#529](https://github.com/Sealos/flint/issues/529)) ([3dfce49](https://github.com/Sealos/flint/commit/3dfce49957dddde1c5a236cbdaf6c87f430e226a))
* **app:** keep the row menu open when the row narrows ([#583](https://github.com/Sealos/flint/issues/583)) ([fd0c182](https://github.com/Sealos/flint/commit/fd0c1820b4f0ca8b9594c7fc7b378faf1dc5d678))
* **app:** name the target first in unlock and trust dialogs ([#556](https://github.com/Sealos/flint/issues/556)) ([8861b09](https://github.com/Sealos/flint/commit/8861b090ea3016591d222fb4a9157b3734114c8c))
* **app:** rank the resource switcher by relevance ([#531](https://github.com/Sealos/flint/issues/531)) ([05a935a](https://github.com/Sealos/flint/commit/05a935a1157edd583c3c96ffc091999d6f3907af))
* **app:** restore the list's text filter on go back ([#535](https://github.com/Sealos/flint/issues/535)) ([85e7249](https://github.com/Sealos/flint/commit/85e72495598b5ac4d2f32bc8a0d5369a1db7dddd))
* **app:** scroll a long fetch error and keep retry visible ([#594](https://github.com/Sealos/flint/issues/594)) ([72f2be8](https://github.com/Sealos/flint/commit/72f2be86d8c5fec50912e087cacca675d335534b))
* **app:** show the full namespace focus ring and keep sidebar rows readable ([#553](https://github.com/Sealos/flint/issues/553)) ([98dcb48](https://github.com/Sealos/flint/commit/98dcb48e29d836dbba2d30ce56415536c54fd9a2))
* **app:** stop calling a failed namespace forbidden in limited lists ([#542](https://github.com/Sealos/flint/issues/542)) ([4ff827a](https://github.com/Sealos/flint/commit/4ff827a10b818f42ee8b3ff0145e53d9a5027c59))
* **app:** tell the yaml editor to reopen an object after its context moved ([#536](https://github.com/Sealos/flint/issues/536)) ([4a18cec](https://github.com/Sealos/flint/commit/4a18cecb91327ca6620d50c2e63982aad3617e9e))
* **app:** wrap notices that end mid-word ([#532](https://github.com/Sealos/flint/issues/532)) ([bddf950](https://github.com/Sealos/flint/commit/bddf9506f9d445a67f1b4a57c594f7eb1220da99))
* **core:** apply the problem hold-down before alerting ([#576](https://github.com/Sealos/flint/issues/576)) ([d52e025](https://github.com/Sealos/flint/commit/d52e025bbe8c7cf73dce9b8a37eb71bf9702a24e))
* **core:** check the current kubeconfig before each write ([#541](https://github.com/Sealos/flint/issues/541)) ([d4bd0c2](https://github.com/Sealos/flint/commit/d4bd0c2b12c17c0d9c9650e68ab4c0af9ec308ce))
* **core:** keep a paused cluster from starting connections ([#559](https://github.com/Sealos/flint/issues/559)) ([68fe7bf](https://github.com/Sealos/flint/commit/68fe7bff4cc6717871e3f64f6079c2fb67b073ad))
* **core:** keep an out-of-order kubeconfig result from disturbing a running check ([#558](https://github.com/Sealos/flint/issues/558)) ([69d52a0](https://github.com/Sealos/flint/commit/69d52a0aece887f9b2884afd27cee9b44a4c4954))
* **core:** keep dependency and protocol traffic out of stderr ([#582](https://github.com/Sealos/flint/issues/582)) ([67f71b3](https://github.com/Sealos/flint/commit/67f71b35bd8dd1f591b9f233fe16f86072c2db96))
* **core:** make kubeconfig reads more consistent ([#555](https://github.com/Sealos/flint/issues/555)) ([1479200](https://github.com/Sealos/flint/commit/14792006670b1eb9b8c80b1d351d62b154af35dc))
* **core:** mark activity calls that cannot be tied to a server ([#557](https://github.com/Sealos/flint/issues/557)) ([7c76bea](https://github.com/Sealos/flint/commit/7c76beacaf89ea91726b45fb0bca3969a608b3fd))
* **core:** remove only activity key drafts a call created ([#528](https://github.com/Sealos/flint/issues/528)) ([ef30431](https://github.com/Sealos/flint/commit/ef30431384bd3352cfea8b1c09ed83af65e8bdd5))
* **core:** shorten error text after redacting it ([#596](https://github.com/Sealos/flint/issues/596)) ([805459f](https://github.com/Sealos/flint/commit/805459f52f303a73e26f926b72d33fc513460dd8))
* **core:** treat a settings file that cannot be edited as unreadable ([#592](https://github.com/Sealos/flint/issues/592)) ([7ec8c66](https://github.com/Sealos/flint/commit/7ec8c66ebc974d55f4b85ca9a213054d60524964))
* **deps:** update url to a patched release ([#570](https://github.com/Sealos/flint/issues/570)) ([2ecf434](https://github.com/Sealos/flint/commit/2ecf434b2ce05b1c00bba3c2ad75f7c17b484f92))
* **mcp:** apply reply redaction to recorded tool arguments ([#574](https://github.com/Sealos/flint/issues/574)) ([f5483f4](https://github.com/Sealos/flint/commit/f5483f4d78652c5b9b4b722875a2dbaf92b42c42))

## [0.4.0](https://github.com/Sealos/flint/compare/v0.3.1...v0.4.0) (2026-11-22)


### Features

* **app:** add delete, scale, restart, cordon and drain ([#395](https://github.com/Sealos/flint/issues/395)) ([c7a730a](https://github.com/Sealos/flint/commit/c7a730a1b6c529e71450ea19652d79974cddb575))
* **app:** edit yaml with review, apply and conflict reload ([#393](https://github.com/Sealos/flint/issues/393)) ([6c096ca](https://github.com/Sealos/flint/commit/6c096caf0f8e8b053aadad40e500f6b406b266ed))


### Bug Fixes

* **app:** down from the list filter selects the first row ([#455](https://github.com/Sealos/flint/issues/455)) ([d4e9cc8](https://github.com/Sealos/flint/commit/d4e9cc800b61b35399b2be2815c32c0f2df92174))
* **app:** keep list columns still while typing in the filter ([#477](https://github.com/Sealos/flint/issues/477)) ([1dd0b35](https://github.com/Sealos/flint/commit/1dd0b35a6ce599c817b6f9f2cf0b7f42a03330fd))
* **app:** keep name and status readable in a narrow list ([#494](https://github.com/Sealos/flint/issues/494)) ([72e5fbd](https://github.com/Sealos/flint/commit/72e5fbde0abc965b78161fd4e30683a921e7b6d0))
* **app:** make the namespace picker keyboard-operable ([#504](https://github.com/Sealos/flint/issues/504)) ([a2ba73c](https://github.com/Sealos/flint/commit/a2ba73c84eeab40005fc7ddc8cd6c489fd6851a2)), closes [#422](https://github.com/Sealos/flint/issues/422)
* **app:** name the missing namespace in the empty list and offer Show All ([#486](https://github.com/Sealos/flint/issues/486)) ([74623f9](https://github.com/Sealos/flint/commit/74623f91a7799872914db38526adbc9f0a6d849e))
* **app:** never preselect quit in the command palette ([#452](https://github.com/Sealos/flint/issues/452)) ([8eaaa2c](https://github.com/Sealos/flint/commit/8eaaa2c0c468259e8a86bc24345bef25aaa28a9a))
* **app:** raise the contrast of the disconnected dot ([#483](https://github.com/Sealos/flint/issues/483)) ([952684c](https://github.com/Sealos/flint/commit/952684c5483d07aef90d608d8279c4d0da592ee5))
* **app:** rank listed namespaces above a typed partial name ([#480](https://github.com/Sealos/flint/issues/480)) ([7007897](https://github.com/Sealos/flint/commit/70078979e6a130af7d837709801a808b508787dd))
* **app:** run a write confirmation once ([#471](https://github.com/Sealos/flint/issues/471)) ([c7d8a80](https://github.com/Sealos/flint/commit/c7d8a80460d7315ba2e0384e601610c5e302da19))
* **app:** set a minimum window size and a detail-only narrow layout ([#517](https://github.com/Sealos/flint/issues/517)) ([fc359aa](https://github.com/Sealos/flint/commit/fc359aaef1a457c550df0854cfa5e9f648ce1b2f))
* **app:** show a cluster's connection trouble in the sidebar ([#472](https://github.com/Sealos/flint/issues/472)) ([1ac1d27](https://github.com/Sealos/flint/commit/1ac1d27c9f43dd579a91efe491d57a74975030e2))
* **app:** show a forbidden kind as no access at once ([#516](https://github.com/Sealos/flint/issues/516)) ([711168a](https://github.com/Sealos/flint/commit/711168a4cdd92e950a567e43f4fd4a40d1c9a33d)), closes [#411](https://github.com/Sealos/flint/issues/411)
* **app:** show cleaned server addresses in the sidebar and dialogs ([#485](https://github.com/Sealos/flint/issues/485)) ([f7438ad](https://github.com/Sealos/flint/commit/f7438ada5d0c210fe0e708c6d38ecdf747e73f11))
* **app:** show distinct, single-line cluster names in dialogs ([#524](https://github.com/Sealos/flint/issues/524)) ([dcdf1f6](https://github.com/Sealos/flint/commit/dcdf1f6c0786c8f9e7459d58335d9e5fd0843975))
* **app:** show stale detail as stale and refetch it on reconnect ([#514](https://github.com/Sealos/flint/issues/514)) ([cbf167d](https://github.com/Sealos/flint/commit/cbf167db15ee13048f24f693afe9e8f8d078f8d3))
* **app:** tell apart custom cluster names that look alike ([#470](https://github.com/Sealos/flint/issues/470)) ([53c544c](https://github.com/Sealos/flint/commit/53c544c33427e78d08871ec7a6824adb202362ec))
* **core:** bind a reviewed write to its credential ([#492](https://github.com/Sealos/flint/issues/492)) ([f8a7e56](https://github.com/Sealos/flint/commit/f8a7e56173d64d6935d9c99037126e7bafedbadf))
* **core:** bind a reviewed write to its whole connection definition ([#465](https://github.com/Sealos/flint/issues/465)) ([b678e3e](https://github.com/Sealos/flint/commit/b678e3e2372ad1738128bd9c7fa8f9132db39b56))
* **core:** count only known local tools as local clusters ([#500](https://github.com/Sealos/flint/issues/500)) ([5faaad9](https://github.com/Sealos/flint/commit/5faaad99ca83d23813f408a97814649ccbc76010))
* **core:** filter the log open failure and flush once at quit ([#401](https://github.com/Sealos/flint/issues/401)) ([e43ced1](https://github.com/Sealos/flint/commit/e43ced15bc04f43df43f1f02055cf23290b4feca))
* **core:** free the api error test server responses ([#513](https://github.com/Sealos/flint/issues/513)) ([fe26714](https://github.com/Sealos/flint/commit/fe2671487a262381a6f8d0f527b07972e4f7ddb6))
* **core:** handle escaped and single quotes in error summaries ([#521](https://github.com/Sealos/flint/issues/521)) ([12be899](https://github.com/Sealos/flint/commit/12be899ae858a4ad94e3374081f5d294dfbfef80))
* **core:** hold protection changes until a kubeconfig is readable ([#515](https://github.com/Sealos/flint/issues/515)) ([e276c5f](https://github.com/Sealos/flint/commit/e276c5f7dcf41d0daaa09283a8a313e950c415e9))
* **core:** keep clusters listed during a partial kubeconfig write ([#508](https://github.com/Sealos/flint/issues/508)) ([91f60a7](https://github.com/Sealos/flint/commit/91f60a7041b89b03839b0820ab60890dabae8b4b))
* **core:** keep sync error text short and clean ([#491](https://github.com/Sealos/flint/issues/491)) ([9a793d3](https://github.com/Sealos/flint/commit/9a793d39f238f4b4943804b448da6be5b892cf3b))
* **core:** more complete gitops detection for write warnings ([#509](https://github.com/Sealos/flint/issues/509)) ([d60e9b1](https://github.com/Sealos/flint/commit/d60e9b1165a3c0cdd0aace6d227d45d82c0b60bb)), closes [#211](https://github.com/Sealos/flint/issues/211)
* **core:** publish a resynced list and its live state together ([#481](https://github.com/Sealos/flint/issues/481)) ([543b2de](https://github.com/Sealos/flint/commit/543b2de4d7103bbc69fd99199cc0a254c961ba18))
* **core:** report routine relists and retried refusals precisely ([#497](https://github.com/Sealos/flint/issues/497)) ([80af9ff](https://github.com/Sealos/flint/commit/80af9ff68f996e78188d46707dd012577f399d73))
* **core:** tidy error summaries and report pods when a drain stops early ([#507](https://github.com/Sealos/flint/issues/507)) ([1ffb559](https://github.com/Sealos/flint/commit/1ffb559cc74e38a61162c2ab8af17883449b8cca))
* **core:** tidy write error text and recheck the gate during a drain ([#482](https://github.com/Sealos/flint/issues/482)) ([8c84d4d](https://github.com/Sealos/flint/commit/8c84d4dcf74670c5db3bcc8ef32b346fa921b516))
* **core:** track the cluster entry's file and say why a pin was refused ([#398](https://github.com/Sealos/flint/issues/398)) ([4144066](https://github.com/Sealos/flint/commit/4144066d56c53875b40c3a334996ee69e156fa71))
* **core:** word a stale launch pin without claiming the server moved ([#428](https://github.com/Sealos/flint/issues/428)) ([2dffbd3](https://github.com/Sealos/flint/commit/2dffbd38b7cd32705f54ec3b13ac78b209eab920))
* **e2e:** ignore unrelated discovery requests in the marker conflict test ([#518](https://github.com/Sealos/flint/issues/518)) ([6085402](https://github.com/Sealos/flint/commit/60854022c53f02b7e7be91e5531a9972cd247f74))
* **logs:** keep a separate backoff and full tooltip for waiting tabs ([#501](https://github.com/Sealos/flint/issues/501)) ([cd853ce](https://github.com/Sealos/flint/commit/cd853ce2a478ce7fb7fd9483c49950f84034ca61))
* **logs:** no stale rows after a trim, and one publish per trim ([#403](https://github.com/Sealos/flint/issues/403)) ([c9d51c2](https://github.com/Sealos/flint/commit/c9d51c2e8c25a15d14e4075319360b7ce0de0661))
* **logs:** say why a pod's logs have not started ([#453](https://github.com/Sealos/flint/issues/453)) ([97b6d71](https://github.com/Sealos/flint/commit/97b6d718afc745d527904d846d8ef6f2f7773868))
* **mcp:** apply masking across whole responses and log tails ([#484](https://github.com/Sealos/flint/issues/484)) ([fa24546](https://github.com/Sealos/flint/commit/fa245461a3f543180581f9e8af078e8cd2793310))
* **mcp:** apply output filtering to every cluster field ([#522](https://github.com/Sealos/flint/issues/522)) ([2dd8c40](https://github.com/Sealos/flint/commit/2dd8c405b5659b29d4dc939f5950f6c01183852f))
* **mcp:** say when a scope check could not cover everything ([#402](https://github.com/Sealos/flint/issues/402)) ([39744fa](https://github.com/Sealos/flint/commit/39744fa89549b86e91185022f8508936971b2e5b))

## [0.3.1](https://github.com/Sealos/flint/compare/v0.3.0...v0.3.1) (2026-11-21)

### Upgrade note

An existing `ai_exposed_clusters` scope that names a kind by an alias (`pod`, `Deployment`, `deploy`) used to grant nothing for that name. After this upgrade it grants that kind to AI agents. Review hand-written `kinds` lists before upgrading, and remove any name agents should not read.


### Features

* **app:** custom cluster names ([#358](https://github.com/Sealos/flint/issues/358)) ([22e361f](https://github.com/Sealos/flint/commit/22e361fae18ffb7556b816f26483a268327a3f69))
* **app:** mark objects managed by argo cd or flux ([#368](https://github.com/Sealos/flint/issues/368)) ([3e80c25](https://github.com/Sealos/flint/commit/3e80c2514f72afe9fdb0ee4443e2fcac4f6380d5))
* **core:** add the write module and shared confirmation ([#380](https://github.com/Sealos/flint/issues/380)) ([8b86f09](https://github.com/Sealos/flint/commit/8b86f09d6d462d51fd6c051f654e6a8d779673dc))
* **core:** make the write gate the only way to a client that can write ([#369](https://github.com/Sealos/flint/issues/369)) ([662a672](https://github.com/Sealos/flint/commit/662a6720ec57e5e9179fddc402ed9a21dd225dcc))


### Bug Fixes

* **app:** keep a cluster's trust state consistent while settings update ([#382](https://github.com/Sealos/flint/issues/382)) ([510cb7c](https://github.com/Sealos/flint/commit/510cb7cb1b07118e67922416d906211c8912e0f1))
* **app:** keep context menus inside narrow and short windows ([#392](https://github.com/Sealos/flint/issues/392)) ([5a8ee97](https://github.com/Sealos/flint/commit/5a8ee9710dccf36f6c2a32eca842e26712f71013))
* **app:** keep long names inside the row context menu ([#339](https://github.com/Sealos/flint/issues/339)) ([5c11ad9](https://github.com/Sealos/flint/commit/5c11ad9131ae001325f42a077793ffe37e651b48))
* **app:** keep masked secret columns out of filter, sort and width ([#340](https://github.com/Sealos/flint/issues/340)) ([d20c0cb](https://github.com/Sealos/flint/commit/d20c0cb5b88e5e502d84c84f8f7ef751135e4ffe))
* **app:** name the appimage in flint mcp --help ([#357](https://github.com/Sealos/flint/issues/357)) ([b3b1afd](https://github.com/Sealos/flint/commit/b3b1afd5120994a84018d8951b6d88923998d3cd))
* **app:** report discarded and refused terminal input accurately ([#356](https://github.com/Sealos/flint/issues/356)) ([2f9da83](https://github.com/Sealos/flint/commit/2f9da8362c72f50f19909474a4b490479348f7c4))
* **core:** decide safe secret columns by role and position ([#344](https://github.com/Sealos/flint/issues/344)) ([b9191c1](https://github.com/Sealos/flint/commit/b9191c13bd2586393ac0cd0f0e81d1d26a457d7f))
* **core:** event coalescing edge cases ([#362](https://github.com/Sealos/flint/issues/362)) ([7ce3b8b](https://github.com/Sealos/flint/commit/7ce3b8ba0404d8bc4826a054adb26115ca538f76))
* **core:** harden the read-only client and client construction ([#397](https://github.com/Sealos/flint/issues/397)) ([45d8274](https://github.com/Sealos/flint/commit/45d8274542d5d04a2944afe8ecaeb703fdbe0604))
* **core:** keep a shown log tab from being trimmed and seal ended streams ([#370](https://github.com/Sealos/flint/issues/370)) ([f35fbba](https://github.com/Sealos/flint/commit/f35fbbacf963460b4fa1ab57d9b00f36ea625d5d))
* **core:** keep credentials out of an exec request's debug output ([#365](https://github.com/Sealos/flint/issues/365)) ([9f8267c](https://github.com/Sealos/flint/commit/9f8267c5b0eb6f3741e5adc87a1bedc05a3ac5df))
* **core:** open the log file off the startup path and close its gaps ([#375](https://github.com/Sealos/flint/issues/375)) ([2670cc7](https://github.com/Sealos/flint/commit/2670cc711778f640be3aa79a196252124abb4d12))
* **core:** retry only read requests ([#379](https://github.com/Sealos/flint/issues/379)) ([0f6f619](https://github.com/Sealos/flint/commit/0f6f6191854073e35ec717a1064de221924a3ae6))
* **core:** tell the dock which context changes are confirmed ([#390](https://github.com/Sealos/flint/issues/390)) ([258b43a](https://github.com/Sealos/flint/commit/258b43a755c756dbd80703dccd47396a68fd90f3))
* **core:** tell when input was lost to a fallback shell that exits at once ([#396](https://github.com/Sealos/flint/issues/396)) ([344f978](https://github.com/Sealos/flint/commit/344f9787ffda6ac881520857ee9e17203ca5c4b5))
* **mcp:** do not echo raw values in wrong-type argument errors ([#387](https://github.com/Sealos/flint/issues/387)) ([5191e11](https://github.com/Sealos/flint/commit/5191e11158bcd4c1fe813750b0663d2852243600))
* **mcp:** give setup advice and settings errors that work without the app ([#384](https://github.com/Sealos/flint/issues/384)) ([6a0d829](https://github.com/Sealos/flint/commit/6a0d829ea29f1cd39fbd756f22ba0d0e98f0d47b))
* **mcp:** record no unvalidated arguments for calls refused before admission ([#385](https://github.com/Sealos/flint/issues/385)) ([387350e](https://github.com/Sealos/flint/commit/387350ec5dd47c7203902fd8ebfa16f6d31225f6))
* **mcp:** redact file paths in kubeconfig errors ([#386](https://github.com/Sealos/flint/issues/386)) ([c0d6321](https://github.com/Sealos/flint/commit/c0d6321cab32647681c859f80e94b98f509cd00c))
* **mcp:** reject unsupported tool arguments ([#347](https://github.com/Sealos/flint/issues/347)) ([65cd05e](https://github.com/Sealos/flint/commit/65cd05eac7c4b7475056d40f15eb69d954ca8856))
* **mcp:** release cancelled calls and always finish shutdown ([#363](https://github.com/Sealos/flint/issues/363)) ([b40b418](https://github.com/Sealos/flint/commit/b40b4181c6778e7d16debdfa29242c6217031d11))
* **mcp:** report an out-of-scope request as out of scope ([#378](https://github.com/Sealos/flint/issues/378)) ([150ba8f](https://github.com/Sealos/flint/commit/150ba8f838bf13472f5575ba28e82c39c15e95d0))
* **mcp:** resolve hand-written ai scopes and report what matches nothing ([#373](https://github.com/Sealos/flint/issues/373)) ([cb5a457](https://github.com/Sealos/flint/commit/cb5a457a37531f1d2a86fd3baba33c589cb4c3b2))
* **mcp:** say when an exposed context is missing from the loaded kubeconfig ([#360](https://github.com/Sealos/flint/issues/360)) ([a30a71a](https://github.com/Sealos/flint/commit/a30a71ae0f974730baa7cc956abe5e984c32d082))
* **mcp:** show the settings path order in flint-mcp --help ([#355](https://github.com/Sealos/flint/issues/355)) ([449ae1e](https://github.com/Sealos/flint/commit/449ae1ed4eb21d97cd6af7d8a149354e6a758645))
* **mcp:** treat a client that stops reading with a full queue as gone ([#388](https://github.com/Sealos/flint/issues/388)) ([b69e34c](https://github.com/Sealos/flint/commit/b69e34c92763998a60f79d98ea4c2ba5a3161609))


### Performance

* **core:** keep failed polls and pruned strings out of the shrink mark ([#377](https://github.com/Sealos/flint/issues/377)) ([ccaf496](https://github.com/Sealos/flint/commit/ccaf49648678111067c75c4f6c26943a5a645d87))
* **core:** shrink the interner by peak capacity and completed list sizes ([#348](https://github.com/Sealos/flint/issues/348)) ([0a24cb8](https://github.com/Sealos/flint/commit/0a24cb83baf38d43c2910a05da86f51d5e1bf907))

## [0.3.0](https://github.com/Sealos/flint/compare/v0.2.1...v0.3.0) (2026-11-20)


### Features

* **app:** resource switcher, pane keys and go back ([#244](https://github.com/Sealos/flint/issues/244)) ([dec65e1](https://github.com/Sealos/flint/commit/dec65e16bdd53487b543254427acfb52b7715c90))
* **logs:** show only matching lines, an errors-only view and context lines ([#291](https://github.com/Sealos/flint/issues/291)) ([fd7b8a6](https://github.com/Sealos/flint/commit/fd7b8a686c3052881347a813b599e717ffb1cc1e))
* **mcp:** a GPUI-free `flint-mcp` for Linux (x86_64 and aarch64), attached to each release ([#306](https://github.com/Sealos/flint/issues/306)) ([1593367](https://github.com/Sealos/flint/commit/1593367)), closes [#275](https://github.com/Sealos/flint/issues/275)
* **mcp:** limit an exposed cluster to chosen namespaces and kinds ([#241](https://github.com/Sealos/flint/issues/241)) ([7bc7c7f](https://github.com/Sealos/flint/commit/7bc7c7f2fa8804a4996998248d0281cf6acb8042))
* **mcp:** record every agent call and show it per cluster ([#286](https://github.com/Sealos/flint/issues/286)) ([b4e4d7d](https://github.com/Sealos/flint/commit/b4e4d7de754e21086e8c618fb5180c2ab2306ea6)), closes [#69](https://github.com/Sealos/flint/issues/69)
* write a rotated log file, and ask for it in the bug template ([#312](https://github.com/Sealos/flint/issues/312)) ([d476ae8](https://github.com/Sealos/flint/commit/d476ae81636e41ff2f602fad555c7bd3ca5adcf7))


### Bug Fixes

* **app:** esc leaves the list filter, and go back skips the current place ([#317](https://github.com/Sealos/flint/issues/317)) ([c9c4949](https://github.com/Sealos/flint/commit/c9c49498efbe3bba187e33dcc363692cdf2c7bfa))
* **core:** ask for no events once a detail read's deadline is spent ([#284](https://github.com/Sealos/flint/issues/284)) ([cdcb39a](https://github.com/Sealos/flint/commit/cdcb39a73cbbbb5f9a3918b4f1f6f9761fec6a61))
* **core:** cancel the detail fetch when its pane closes ([#281](https://github.com/Sealos/flint/issues/281)) ([669be33](https://github.com/Sealos/flint/commit/669be335e0dc04754455449487b905fdfdf5e10a)), closes [#258](https://github.com/Sealos/flint/issues/258)
* **core:** context pin follow-ups for exec and log sessions ([#303](https://github.com/Sealos/flint/issues/303)) ([fba19ad](https://github.com/Sealos/flint/commit/fba19ad0f54148b21e85e858d18a4f16fcc2b08b))
* **core:** end an exec session when its context is re-pointed to another server ([#290](https://github.com/Sealos/flint/issues/290)) ([57dcb41](https://github.com/Sealos/flint/commit/57dcb41ca1675a0c22db6ac15968daa5ef2c8505)), closes [#260](https://github.com/Sealos/flint/issues/260)
* **core:** exec plugin terminal edge cases after [#283](https://github.com/Sealos/flint/issues/283) ([#293](https://github.com/Sealos/flint/issues/293)) ([d7528a3](https://github.com/Sealos/flint/commit/d7528a37272bfdde234d0240fbdc5b636502a94c)), closes [#288](https://github.com/Sealos/flint/issues/288)
* **core:** keep exec plugin queue order, skip the login cooldown when the plugin never started ([#318](https://github.com/Sealos/flint/issues/318)) ([1e63ec5](https://github.com/Sealos/flint/commit/1e63ec518ec604c0f9b302ea492ce395b777fb1d))
* **core:** keep pruning the watch interner during steady churn ([#282](https://github.com/Sealos/flint/issues/282)) ([e599423](https://github.com/Sealos/flint/commit/e599423787471dc86522ecba226b26bf1c915f22)), closes [#257](https://github.com/Sealos/flint/issues/257)
* **core:** kill exec auth plugins that outlive the connect timeout ([#283](https://github.com/Sealos/flint/issues/283)) ([cf2098d](https://github.com/Sealos/flint/commit/cf2098de9185880930699e2b3c6000e02607f77b)), closes [#253](https://github.com/Sealos/flint/issues/253)
* **core:** read the kubelet's refusal only when launching an exec, from a plain 500 ([#289](https://github.com/Sealos/flint/issues/289)) ([31b0346](https://github.com/Sealos/flint/commit/31b034679e01e2c05186a6fcf3255d010d99dd64)), closes [#262](https://github.com/Sealos/flint/issues/262)
* **core:** show the kubelet's reason when a shell can't open in a stopped container ([#287](https://github.com/Sealos/flint/issues/287)) ([c70b7ad](https://github.com/Sealos/flint/commit/c70b7add4300dcc235b3d952333a5862b4862d6c)), closes [#262](https://github.com/Sealos/flint/issues/262)
* **logs:** plan again when a log tab closes ([#302](https://github.com/Sealos/flint/issues/302)) ([99da87a](https://github.com/Sealos/flint/commit/99da87a6a30c7140a87f489da260dec2a248aa35))
* **mcp:** agent activity log follow-ups ([#304](https://github.com/Sealos/flint/issues/304)) ([f147af3](https://github.com/Sealos/flint/commit/f147af36cf2c50516c2fc285b50c5189067338c2))


### Performance

* **core:** bound the core event queue ([#299](https://github.com/Sealos/flint/issues/299)) ([37c3f1f](https://github.com/Sealos/flint/commit/37c3f1f831c3a6b3b5c5003a10c0035c149f70f5))
* **core:** budget queued exec input bytes ([#294](https://github.com/Sealos/flint/issues/294)) ([904fbe3](https://github.com/Sealos/flint/commit/904fbe3ed515ab667fed889e7e67e4a997749061))
* **core:** keep a relist's strings without rehashing every row ([#300](https://github.com/Sealos/flint/issues/300)) ([0082f90](https://github.com/Sealos/flint/commit/0082f904004799cff31be1e671816ffd243221a3)), closes [#295](https://github.com/Sealos/flint/issues/295)
* **core:** shrink the interner after small scale-downs, and drop superseded rows' strings ([#305](https://github.com/Sealos/flint/issues/305)) ([ba3699e](https://github.com/Sealos/flint/commit/ba3699ed8e8c9531ca270765fa4cafc7edc5e79a))
* **logs:** share one memory budget across open log tabs ([#285](https://github.com/Sealos/flint/issues/285)) ([ef7ae9f](https://github.com/Sealos/flint/commit/ef7ae9f07ecfac0b931434fab6a1d6e1ae36ca74)), closes [#254](https://github.com/Sealos/flint/issues/254)
* **mcp:** bound in-flight tool calls and queued replies ([#292](https://github.com/Sealos/flint/issues/292)) ([b597113](https://github.com/Sealos/flint/commit/b597113e63d0e17f0b18dab1c7083051dead6474))

## [0.2.1](https://github.com/Sealos/flint/compare/v0.2.0...v0.2.1) (2026-11-20)


### Features

* **app:** command palette and standard macOS menus as registry actions ([#220](https://github.com/Sealos/flint/issues/220)) ([8eea2ba](https://github.com/Sealos/flint/commit/8eea2ba6424fb965bd3afef9f884a27feae54828))
* **app:** protect clusters by default and gate exec ([#234](https://github.com/Sealos/flint/issues/234)) ([f62a2a8](https://github.com/Sealos/flint/commit/f62a2a87d182cc8abb348fd9050c2b56f6dafed5))
* **app:** remember each list's sort per cluster and kind ([#237](https://github.com/Sealos/flint/issues/237)) ([e853061](https://github.com/Sealos/flint/commit/e853061e64532f12c4cacb1ac728c8350e340a57))
* **cli:** list commands and environment variables in --help, quiet logs by default ([#230](https://github.com/Sealos/flint/issues/230)) ([a1fb27b](https://github.com/Sealos/flint/commit/a1fb27bc0521fe94f62f76551a0c676bc5cdffb6))
* **mcp:** redact credentials in pod logs and events served to agents ([#221](https://github.com/Sealos/flint/issues/221)) ([0a69419](https://github.com/Sealos/flint/commit/0a694192d3e92ef2d86e27ff80e27dcae94d70c0))
* **release:** ship Flint.app in a DMG with each release ([#193](https://github.com/Sealos/flint/issues/193)) ([85996d7](https://github.com/Sealos/flint/commit/85996d763933e7da03ceec9f4202e51bbfc15505))
* **site:** switch the app icon to the flat faceted stone ([#233](https://github.com/Sealos/flint/issues/233)) ([dfe2adf](https://github.com/Sealos/flint/commit/dfe2adf57d67c89613c77ea6f818106014689e5e))


### Bug Fixes

* **app:** close the dock tab on Cmd-W, and ask before closing or quitting while sessions run ([#206](https://github.com/Sealos/flint/issues/206)) ([b6717e2](https://github.com/Sealos/flint/commit/b6717e2ee9771e8214601ac6001201cb234fe8c3))
* **app:** palette context matching, popups and live choices ([#225](https://github.com/Sealos/flint/issues/225)) ([288f3fb](https://github.com/Sealos/flint/commit/288f3fbce2c7db2e48ed3ab3a96ba5d6b2799112))
* **app:** release a closed view's focused text field ([#176](https://github.com/Sealos/flint/issues/176)) ([2e121f9](https://github.com/Sealos/flint/commit/2e121f92cf0fcb35a87090ed90ce56e8837cb47a))
* **e2e:** count only requests on connections opened after the app launched ([#242](https://github.com/Sealos/flint/issues/242)) ([c34ab39](https://github.com/Sealos/flint/commit/c34ab39c1988662c7cf63ed036f7bc2244493c6e))
* **mcp:** close credential redaction gaps from [#224](https://github.com/Sealos/flint/issues/224) ([#235](https://github.com/Sealos/flint/issues/235)) ([15daf11](https://github.com/Sealos/flint/commit/15daf1127566a32c130d27383750b0e0aa36b241))
* **mcp:** close redaction gaps in dsn delimiters, set-cookie arrays and single-quoted cookies ([#240](https://github.com/Sealos/flint/issues/240)) ([84eb3e1](https://github.com/Sealos/flint/commit/84eb3e1b2cb25e74c9ddaa94e5fe7dc608964d2d))
* **mcp:** refuse names that are not single path segments, and redact secret lists without item kinds ([#243](https://github.com/Sealos/flint/issues/243)) ([dd6b6cc](https://github.com/Sealos/flint/commit/dd6b6cc2a6ad48cbed45ba5ff8385f1dea90bb40))

## [0.2.0](https://github.com/Sealos/flint/compare/v0.1.1...v0.2.0) (2026-11-20)


### Features

* **app:** action registry for every interactive control ([#64](https://github.com/Sealos/flint/issues/64)) ([8d6251f](https://github.com/Sealos/flint/commit/8d6251fca2bdb2f5f9d0cca0d8a6247b7ab0ae81))
* **app:** automation channel for test builds ([#92](https://github.com/Sealos/flint/issues/92)) ([fd71eff](https://github.com/Sealos/flint/commit/fd71eff125a81b7fc7cf8c9d745cd054e32404ca))
* **app:** bottom dock and pod log viewer with save to file ([#95](https://github.com/Sealos/flint/issues/95)) ([59aac98](https://github.com/Sealos/flint/commit/59aac98ba1b52a41e2e2b5b17da46c86083a4168)), closes [#75](https://github.com/Sealos/flint/issues/75)
* **app:** exec terminal tab in the dock ([#106](https://github.com/Sealos/flint/issues/106)) ([f8b1af6](https://github.com/Sealos/flint/commit/f8b1af6d96d563a93cb2110ce6caf2d463b701f1)), closes [#14](https://github.com/Sealos/flint/issues/14)
* **app:** open logs and a shell from list rows ([#146](https://github.com/Sealos/flint/issues/146)) ([194a79c](https://github.com/Sealos/flint/commit/194a79c5bcad2c70e9cca609712172b47d4ffd5e))
* **core:** add pod exec sessions over websocket ([#72](https://github.com/Sealos/flint/issues/72)) ([5b398d6](https://github.com/Sealos/flint/commit/5b398d6f2398f9165ec2fa828bac7dec9123108f))
* **core:** follow logs across a workload's pods ([#91](https://github.com/Sealos/flint/issues/91)) ([2f3e052](https://github.com/Sealos/flint/commit/2f3e052310353ec0cb66126c2d31a75625a43f35))
* **core:** stream pod logs into a ring buffer with search and severity ([#71](https://github.com/Sealos/flint/issues/71)) ([0407b89](https://github.com/Sealos/flint/commit/0407b893ffbf456877b73cd0c709befc4054da77))
* **e2e:** fake exec WebSocket with a scripted shell ([#168](https://github.com/Sealos/flint/issues/168)) ([b441483](https://github.com/Sealos/flint/commit/b4414836fbc49af39ec1f1f901f05720f6b5e87f))
* **release:** ship a Linux AppImage ([#94](https://github.com/Sealos/flint/issues/94)) ([35821b6](https://github.com/Sealos/flint/commit/35821b6399525f179d05faccda44fdd1411e5c71))
* **site:** obsidian stone app icon, favicon and wordmark ([#99](https://github.com/Sealos/flint/issues/99)) ([4965fb8](https://github.com/Sealos/flint/commit/4965fb829c4e856d8bf1984b40e7d2a686dcd3ed))
* **ui:** color pod status cells and keep the list readable in narrow windows ([#61](https://github.com/Sealos/flint/issues/61)) ([7c04c57](https://github.com/Sealos/flint/commit/7c04c57fc47ee672f5b14a0fa201465d371c84e0))


### Bug Fixes

* **app:** a one-row log toolbar, plain errors, short timestamps and per-pod prefixes ([b12ce93](https://github.com/Sealos/flint/commit/b12ce930703e9e2c31dcfc095a2d230fb001221a))
* **app:** container pickers for Logs, reasons under the pane's buttons, plain refusals ([ddc874d](https://github.com/Sealos/flint/commit/ddc874de05e0aad977ce73d1e9ae5600d19280cc))
* **app:** dock tabs that stay in view, name their cluster and restart ([5dd5a50](https://github.com/Sealos/flint/commit/5dd5a50696b55689bede82c775736fd79a0727a6))
* **app:** remove only an automation socket, not a file that reused its inode ([#163](https://github.com/Sealos/flint/issues/163)) ([c3f478d](https://github.com/Sealos/flint/commit/c3f478d6ad740da20c01fb1f2eb29271b41aa16e))
* **core:** close the exec connection when a shell session ends ([1100737](https://github.com/Sealos/flint/commit/11007370f5e43e7057111899939bb4c21a56f7c3))
* **core:** exec ends on a broken connection, TCP keepalive, and plain log lines ([0bcdf69](https://github.com/Sealos/flint/commit/0bcdf695e260978899709bd7b1b5d2a84ed4b37b))
* **core:** follow a pod that matches the selector again ([#96](https://github.com/Sealos/flint/issues/96)) ([2858ab2](https://github.com/Sealos/flint/commit/2858ab2686d8dce1a5495d19ba5d1316d6607512))
* **core:** jitter watch reconnect backoff on macOS ([#55](https://github.com/Sealos/flint/issues/55)) ([77b7bab](https://github.com/Sealos/flint/commit/77b7babdd6884f6b28b8ee851d3bb426479d9048))
* **core:** resolve kind short names and name the failing endpoint in errors ([#77](https://github.com/Sealos/flint/issues/77)) ([b804ad9](https://github.com/Sealos/flint/commit/b804ad9c56b454df8b4463b880f017db05e86e61))
* **core:** say network, TLS and HTTP errors in plain words ([#142](https://github.com/Sealos/flint/issues/142)) ([a2b35c2](https://github.com/Sealos/flint/commit/a2b35c2cf572dab73a1df9772a874796837e390a))
* **core:** say the pod was deleted when a pod log ends on a graceful delete ([#158](https://github.com/Sealos/flint/issues/158)) ([96c9686](https://github.com/Sealos/flint/commit/96c96862253720ac983b58700bafe0ebbb77909c))
* **ui:** lay out list columns again when a snapshot arrives ([#144](https://github.com/Sealos/flint/issues/144)) ([ac1c916](https://github.com/Sealos/flint/commit/ac1c91602b668356201468c9e312df8de66ae668))
* **ui:** release the workspace from automation and forget stale discovery ([#145](https://github.com/Sealos/flint/issues/145)) ([3a04853](https://github.com/Sealos/flint/commit/3a04853e06dbd2a44f6a960bc334b22cde977df1))
* **ui:** sidebar, list, navigation and empty-state polish from e2e screenshots ([#118](https://github.com/Sealos/flint/issues/118)) ([057b773](https://github.com/Sealos/flint/commit/057b77374785cf63a14b7970531d4f4f8074731c))


### Performance

* count selected log lines in constant time and copy them off the UI thread ([604b16d](https://github.com/Sealos/flint/commit/604b16df71654c74313fa83a319111b8930fd2d0))
* faster log search, and scan hidden tabs only when shown ([604b16d](https://github.com/Sealos/flint/commit/604b16df71654c74313fa83a319111b8930fd2d0))

## [0.1.1](https://github.com/Sealos/flint/compare/v0.1.0...v0.1.1) (2026-11-19)


### Features

* **ui:** add Flint Light and Flint Dark themes with orange accent and appearance setting ([#52](https://github.com/Sealos/flint/issues/52)) ([3cb2a77](https://github.com/Sealos/flint/commit/3cb2a77882d3329b08235c8f13f0b8d3a4e333d0))


### CI

* publish releases after attaching binaries ([#49](https://github.com/Sealos/flint/issues/49)) ([f71faad](https://github.com/Sealos/flint/commit/f71faad66c4fea094c0ff9d3865a30663aa84395))

## 0.1.0 (2026-11-19)


### Features

* resource browsing with live lists, navigation and detail view ([#45](https://github.com/Sealos/flint/issues/45)) ([4e841b1](https://github.com/Sealos/flint/commit/4e841b159c853c6d28b2be6c7f3981c7e973f8aa))
