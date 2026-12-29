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
| Archivos | disco, en `/data/files`, solo hasta que se descargan |
| Deteccion de videos | Chromium headless controlado desde Rust |
| Streams HLS/DASH y conversion | `ffmpeg` |
| YouTube y otras webs | `yt-dlp` (con Deno), actualizado a diario al arrancar |

Todo lo persistente esta en el volumen `pixelsave_data`, montado en `/data`.

## Como resuelve un enlace

0. Los enlaces de YouTube van directos a `yt-dlp`. Los de Instagram, X, TikTok y Facebook prueban primero `yt-dlp`, que ve todas las calidades y elige la mejor (hasta 4K), y si falla pasan al navegador.
1. Si el enlace ya apunta a un archivo o manifest, lo descarga directamente.
2. Si no, abre la pagina en Chromium y reune candidatos: elementos `<video>`, metadatos, trafico de red y URLs dentro de JSON o scripts.
3. Los prueba en orden. Los archivos se bajan por HTTP y los streams con `ffmpeg`.
4. Solo da por bueno un archivo si `ffprobe` encuentra audio o video. Si el navegador no lo consigue, o solo saca el audio, se prueba con `yt-dlp`.
5. El resultado se entrega siempre como MP4 con H.264 y AAC, que se ve en cualquier movil o reproductor. Lo que llega en VP9, AV1, HEVC u Opus se convierte.
6. Si el video supera los 360p, el usuario elige la calidad: la original (la maxima) o las habituales por debajo (1080p, 720p, 480p, 360p). La original se entrega al momento; las demas se reducen con `ffmpeg`. Mientras tanto el original espera en `/data/files/{id}.source`.

## Sin historial

No se guarda ninguna lista de descargas. En cuanto el archivo se descarga entero, se borran el archivo y su registro. Si nadie lo descarga, se borra a los `FILE_RETENTION_MINUTES` minutos (15 por defecto). Los archivos van al disco (`/data`), no a la RAM; la RAM solo la usan Chromium y `ffmpeg` mientras procesan.

Todo el trafico saliente pasa por un proxy interno (`src/proxy.rs`) que rechaza IPs privadas, para que nadie use el servicio para alcanzar tu red.

## Buscadores (SEO)

- Titulo, descripcion, Open Graph y Twitter Card para que el enlace se vea bien al compartirlo (`static/og.png`).
- Textos orientados a: sin publicidad, elegir la calidad (1080p a 360p) y descargar videos, GIFs y stickers de Twitter (X) e Instagram.
- Datos estructurados `WebApplication` (con `featureList`) y `FAQPage`, y una seccion de preguntas frecuentes visible.
- `robots.txt` y `sitemap.xml` generados con la direccion del sitio.
- La direccion sale de `PUBLIC_URL` (por ejemplo `https://midominio.com`) o, si esta vacia, de cada peticion.

## API

Las rutas piden la cabecera `X-Client-Id`; la descarga la recibe como `?client_id=`.

- `POST /api/v1/jobs` con `{"url": "..."}`
- `GET /api/v1/jobs/{id}`: con estado `choosing`, `qualities` trae las calidades para elegir (la primera es la original)
- `POST /api/v1/jobs/{id}/quality` con `{"height": 720}`
- `GET /api/v1/jobs/{id}/download`: al terminar una descarga completa (sin `Range`) borra el archivo y el trabajo
- `GET /healthz`

## Desarrollo

No hace falta tener Rust instalado:

```bash
docker build --target test .
```

## Limitaciones

- Solo contenido publico. Para plataformas que exigen sesion se puede aportar un `cookies.txt` (ver `.env.example`).
- YouTube bloquea a menudo las IPs de servidores ("Sign in to confirm you're not a bot"). Si pasa en tu VPS, configura cookies de una cuenta.
- Las plataformas cambian y bloquean a menudo el acceso automatizado: un enlace concreto puede fallar.
- No hay autenticacion ni limite de peticiones. El identificador de cliente separa las descargas de cada navegador, no es una medida de seguridad.

Antes de publicarlo, revisa los terminos de cada plataforma y los permisos sobre el contenido.
