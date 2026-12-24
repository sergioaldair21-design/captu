# Captu

Capturador de pantalla nativo para Windows optimizado para **captura de ventanas y contenido de pestañas**, basado en Rust (`Devolutions/jiffshot`).

## Características

- **Atajo global `Win+Shift+S`:** intercepta el atajo antes que la Herramienta de recortes de Windows mediante hook `WH_KEYBOARD_LL` (mantiene `PrtScn` como respaldo).
- **Captura de ventanas inteligente (`Mode::Window`):** resalta el panel estructural funcional bajo el cursor (por ejemplo, el contenido de una pestaña de Chrome omitiendo la barra de direcciones y las pestañas) usando UI Automation acotado.
  - **Rueda arriba:** subir a la ventana completa.
  - **Rueda abajo:** volver al panel interior.
  - **Arrastrar (>12 px):** seleccionar región libre.
  - **`F`:** capturar monitor completo.
  - **`Esc`:** cancelar.
- **Lupa circular `16×16`:** anclada en la esquina inferior derecha, alterna a arriba-derecha con margen de proximidad ampliado (`144 px`). Cuadrícula par centrada en la intersección exacta de los 4 píxeles centrales.
- **Copiar color hexadecimal:** pulsa **`C`** en el overlay para copiar `#RRGGBB` al portapapeles.
- **Líneas de regla rojo anaranjado (`#E8452C`)** y aviso de ayuda sutil que se desvanece suavemente.
- **Carpeta limpia:** solo se guardan los archivos `.png` (sin archivos `.json` acompañantes).
- **Aislado de Jiffshot oficial:** ejecutable `captu.exe`, configuración en `%APPDATA%\Captu\captu.json`, capturas en `Pictures\Captu`, mutex `Captu.Capture` y pipes `Captu.Editor` / `Captu.Control`.
- **Actualizaciones automáticas:** verifica versiones en GitHub Releases (`sergioaldair21-design/captu`), permite descargar e instalar con respaldo y reinicio automático desde **Ayuda → Buscar actualizaciones**.

## Compilar localmente

Requisitos: Rust (stable) y Visual Studio Build Tools 2022 (C++ + Windows SDK).

```powershell
# Compilación de desarrollo
cargo build -p jiffshot
# Ejecutable generado en: target\debug\captu.exe

# Compilación release independiente (sin DLLs auxiliares)
cargo build --release --locked -p jiffshot --features static-host --target-dir target/static-host
```

## Publicar una nueva versión (auto-actualización)

1. Actualiza `version` en `Cargo.toml` (por ejemplo `1.0.1`).
2. Confirma el cambio y crea un tag `v1.0.1`:
   ```powershell
   git tag v1.0.1
   git push origin main --tags
   ```
3. GitHub Actions (`.github/workflows/release.yml`) compilará `captu.exe`, creará `captu-windows-x64.zip` y publicará la Release en GitHub para que las instancias instaladas puedan actualizarse automáticamente.

## Licencia

Licencia dual MIT / Apache-2.0, siguiendo la base original de [Devolutions/jiffshot](https://github.com/Devolutions/jiffshot).
