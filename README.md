# PixelSave

Descarga videos y audios publicos a partir de su enlace. Un solo binario en Rust, en un solo contenedor.

## Arranque

```bash
docker compose up --build
```

Abre `http://localhost:1234`. No hace falta configurar nada; para cambiar algo, copia `.env.example` a `.env`.

## Que hay dentro del contenedor

| Pieza | Implementacion |
| --- | --- |
| Web y API | axum; HTML, CSS y JS van embebidos en el binario (`static/`) |
| Cola y datos | SQLite, en `/data/pixelsave.db` |
| Workers | tareas de Tokio dentro del mismo proceso |
| Archivos | disco, en `/data/files` |
| Deteccion de videos | Chromium headless controlado desde Rust |
| Streams HLS/DASH | `ffmpeg` |

Todo lo persistente esta en el volumen `pixelsave_data`, montado en `/data`.

## Como resuelve un enlace

1. Si el enlace ya apunta a un archivo o manifest, lo descarga directamente.
2. Si no, abre la pagina en Chromium y reune candidatos: elementos `<video>`, metadatos, trafico de red y URLs dentro de JSON o scripts.
3. Los prueba en orden. Los archivos se bajan por HTTP y los streams con `ffmpeg`.
4. Solo da por bueno un archivo si `ffprobe` encuentra en el audio o video.

Todo el trafico saliente pasa por un proxy interno (`src/proxy.rs`) que rechaza IPs privadas, para que nadie use el servicio para alcanzar tu red.

## API

Las rutas piden la cabecera `X-Client-Id`; la descarga la recibe como `?client_id=`.

- `POST /api/v1/jobs` con `{"url": "..."}`
- `GET /api/v1/jobs?limit=20`
- `GET /api/v1/jobs/{id}`
- `GET /api/v1/jobs/{id}/download`
- `GET /healthz`

## Desarrollo

No hace falta tener Rust instalado:

```bash
docker build --target test .
```

## Limitaciones

- Solo contenido publico. Para plataformas que exigen sesion se puede aportar un `cookies.txt` (ver `.env.example`).
- YouTube no funciona: no entrega el video como archivo ni como stream HLS/DASH. La API rechaza esos enlaces.
- Las plataformas cambian y bloquean a menudo el acceso automatizado: un enlace concreto puede fallar.
- No hay autenticacion ni limite de peticiones. El identificador de cliente separa historiales, no es una medida de seguridad.
- Los trabajos y archivos caducan a las 24 horas.

Antes de publicarlo, revisa los terminos de cada plataforma y los permisos sobre el contenido.
