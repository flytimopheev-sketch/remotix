# Патченные и дополнительные зависимости IronRDP

Здесь лежат локальные копии крейтов IronRDP. Три крейта содержат правки,
которых ещё нет в опубликованных версиях, а два добавлены для переадресации
устройств RDP:

| Каталог             | Крейт                | Версия     | Назначение                     |
| ------------------- | -------------------- | ---------- | ------------------------------ |
| `ironrdp-pdu`       | `ironrdp-pdu`        | 0.9.0      | Standard RDP Security (RC4)    |
| `ironrdp-connector` | `ironrdp-connector`  | 0.10.0     | согласование `PROTOCOL_RDP`    |
| `ironrdp-session`   | `ironrdp-session`    | 0.11.0     | шифрование fast/slow-path      |
| `ironrdp-rdpdr`     | `ironrdp-rdpdr`      | 0.7.0      | диски и принтеры (RDPDR)       |
| `ironrdp-rdpsnd`    | `ironrdp-rdpsnd`     | 0.9.0      | обязательный спутник RDPDR     |

Корневой `Cargo.toml` подключает первые три через `[patch.crates-io]`, а
`ironrdp-rdpdr` и `ironrdp-rdpsnd` — как path-зависимости.

## Что добавлено

Поддержка Standard RDP Security (`PROTOCOL_RDP`, шифр RC4) — порт открытого
апстримного PR IronRDP #2105 «feat(rdpsec): add Standard RDP Security client
support»:

- `ironrdp-pdu/src/rdpsec.rs` — криптодвижок: RC4, MAC, ключи из client/server
  random, Security Exchange PDU;
- `ironrdp-connector` — согласование `PROTOCOL_RDP`, обмен Security Exchange,
  шифрование Client Info и лицензирования;
- `ironrdp-session` — шифрование и дешифрование fast-path/slow-path PDU,
  включая ввод с клавиатуры и мыши.

Переадресация устройств:

- `ironrdp-rdpdr` — протокол MS-RDPEFS; в Remotix используется один
  виртуальный диск с домашним каталогом и один PostScript-принтер;
- `ironrdp-rdpsnd` — канал RDPSND, который Windows требует вместе с RDPDR.
  Аудиовыход в Remotix пока не реализован, поэтому подключён
  `NoopRdpsndBackend`.

## Почему не `vendor/`

`vendor/` пересоздаётся командой `cargo vendor` в CI
(`.github/workflows/build-rpm.yml`), поэтому правки там теряются, а изменённые
файлы ломают контрольные суммы (`cargo` отказывается собирать такой каталог).
Патченные крейты поэтому вынесены в `third_party/` и подключаются через
`[patch.crates-io]` или path-зависимости.

## Обновление

1. При выходе новой версии IronRDP скопировать свежие `vendor/ironrdp-*` в этот
   каталог.
2. Перенести правки — либо удалить каталог и `[patch.crates-io]`, если апстрим
   уже умеет Standard RDP Security.
3. Для RDPDR/RDPSND сохранить path-зависимости либо заменить их на опубликованные
   версии, если они уже содержат нужные исправления.
4. Проверить сборку и тесты `tests/rdpsec.rs`, `rdpdr::tests` и `cargo test`.
