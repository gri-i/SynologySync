# NAS Drive (SynologySync)

Десктопное приложение для Windows на **Rust + Tauri v2** для работы с Synology NAS через **QuickConnect**: встроенный файловый менеджер, управление ссылками общего доступа и фоновая синхронизация папок.

## Возможности

- **Вход через QuickConnect ID** (поддержка логина, пароля DSM и двухфакторной аутентификации / OTP).
- **Файловый менеджер NAS**:
  - просмотр каталогов с навигацией и поиском в текущей папке;
  - загрузка файлов (включая drag-and-drop) и скачивание файлов/папок (папки — в `.zip`);
  - создание ссылок общего доступа (с паролем и сроком действия) и управление активными ссылками.
- **Синхронизация папок**:
  - поддержка нескольких независимых задач синхронизации;
  - 3 режима: `up` (только на NAS), `down` (только с NAS), `both` (в обе стороны, побеждает более новый файл);
  - периодический автозапуск каждые N минут (синхронизация не удаляет файлы ни на ПК, ни на NAS).
- **Интеграция с Windows**:
  - работа в системном трее (открыть окно, синхронизировать все, автозапуск, выход, статус в подсказке);
  - сворачивание в трей при закрытии окна;
  - автозапуск с Windows (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` с флагом `--minimized`);
  - защита от повторного запуска (`single-instance`).

## Структура проекта

```text
public/
  index.html          # веб-интерфейс (HTML/CSS/JS)
src-tauri/
  src/
    main.rs           # точка входа Windows
    lib.rs            # инициализация Tauri, окно, системный трей
    server.rs         # локальный HTTP API (axum)
    synology.rs       # клиент Synology QuickConnect + File Station API
    sync.rs           # менеджер и движок синхронизации папок
    autostart.rs      # управление автозапуском в реестре Windows
  capabilities/       # права окна Tauri
  icons/              # иконки приложения
  tauri.conf.json     # конфигурация сборки и установщика NSIS
  Cargo.toml          # зависимости Rust
```

## Сборка из исходников

Требования: [Rust](https://rustup.rs/), [Node.js](https://nodejs.org/) (для `tauri-cli`) и [Microsoft Edge WebView2](https://developer.microsoft.com/en-us/microsoft-edge/webview2/) (обычно уже установлен в Windows 10/11).

Сборка чистого установщика Windows (NSIS):

```powershell
npx @tauri-apps/cli@2 build
```

Готовый установщик будет создан в:

```text
src-tauri\target\release\bundle\nsis\NAS Drive_1.0.0_x64-setup.exe
```
