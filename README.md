# Lasso (Rust)

Circle to Search для Windows — переписано на Rust. Один `lasso.exe`, без Electron и Python.

Основано на идее проекта [Lasso](https://github.com/alienware377/Lasso-Circle-to-Search-Windows) (MIT).

## Как пользоваться
- **Ctrl+Shift+Space** — режим выбора: экран замирает, тапни слово (выделится абзац),
  проведи по словам или обведи область → Поиск / Копировать / Перевод / Искать фото.
- **Ctrl+Shift+T** — режим перевода: весь текст на экране переводится на месте.
- Левый клик по иконке в трее — режим выбора, правый — меню.
- **Esc** или правый клик — закрыть оверлей. Повторное нажатие хоткея тоже закрывает.

## Автозапуск
Пункт **Start with Windows** в меню трея (при первом запуске включается сам).
Запись хранится в `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, права администратора не нужны.

## Настройки
`%APPDATA%\Lasso\config.json` (пункт «Open settings file» в трее). После правки хоткеев перезапусти программу.
Язык перевода и поисковик переключаются прямо из меню трея.

## Сборка
`cargo build --release` на Windows 10/11, либо через GitHub Actions (`.github/workflows/build.yml`).

## Что не перенесено из оригинала
Движки PP-OCR / Surya / DocLayout, офлайн-перевод NLLB, жесты тачскрина, RadialDeck,
окно настроек. Распознавание — встроенный Windows OCR (нужны языковые пакеты Windows для нужных языков).
