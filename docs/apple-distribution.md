# Apple-дистрибуция singctl

Сквозной путь для macOS-сборки singctl: Developer ID, подпись, notarization и
раздача команды. Team ID проекта — `S3UCF4USYC`.

## Apple Developer

Создайте App IDs `com.singctl.proxy` и `com.singctl.proxy.netext`, включите
App Group `group.com.singctl.proxy`, Network Extensions и получите сертификаты
Developer ID Application и Developer ID Installer. Проверьте сертификаты:

```sh
security find-identity -v -p codesigning
```

Для notarization сохраните учётные данные через `xcrun notarytool
store-credentials`.

## Сборка

Обычный build содержит все функции; отдельные compile-time variants не требуются.

```sh
make build-macos
lipo -create bin/singctl-darwin-arm64 bin/singctl-darwin-amd64 -output bin/singctl-universal
make app-macos DEVELOPMENT_TEAM=S3UCF4USYC
make pkg-macos PKG_VERSION=x.y.z CLI_BIN=bin/singctl-universal
```

`build-macos` собирает обе CGO-срезы (`arm64` и `amd64`) с релизными тегами;
`lipo` объединяет их в отдельный универсальный `bin/singctl-universal` до подписи (он не конфликтует с тонким `bin/singctl` от `make build`). `app-macos`
собирает универсальные (`arm64 + x86_64`) приложение и встроенное
System Extension. `pkg-macos` получает универсальный CLI через `CLI_BIN` (по умолчанию `bin/singctl-universal`), проверяет универсальность CLI, приложения и
расширения, подписывает CLI с App Group entitlement уже после `lipo` и при
наличии notarization credentials выполняет notarization/stapling. Полный
сценарий `make release-macos RELEASE_VERSION=x.y.z` дополнительно проверяет
обе тонкие срезы CLI (включая извлечённый из `.pkg`) через `lipo -thin` и
`go version -m`.

## CI и установка

`.gitlab-ci.yml` запускает `release:macos` для тегов `vX.Y.Z`, а
`release:publish` загружает артефакты в Generic Package Registry и создаёт
GitLab Release. Go cache и стандартные `go vet`, `go test`, `go build` работают
в `test:go`.

Установите `.pkg` или `Singctl.app` из `.dmg`. При первом запуске одобрите
Network Extension в System Settings → General → Login Items & Extensions.
Подробности per-app режима — в [docs/macos.md](macos.md).
