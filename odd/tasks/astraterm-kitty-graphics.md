# AstraTerm — kitty graphics completo (brecha tras 1.4.0)

Especificación de la brecha entre el kitty graphics que el árbol implementa hoy y el
protocolo completo. No es una entrada de backlog: es el documento de feature que se abre
al atacar la brecha, con specs `S#`, decisiones abiertas `D#` y slices revisables.
Origen: lo explorado en `main` sobre `crates/terminal`, `crates/app` y `crates/renderer`.

## Specs

S1. **La documentación deja de afirmar lo que el código ya no hace.**

S1.1 `docs/TERMINAL_COMPATIBILITY.md:430` deja de listar las transferencias por chunks
    (`m=1`) como rechazadas: se aceptan desde 1.1.0 (`crates/terminal/src/image_decode.rs`
    agrupa por `i=`; commit `e649cc5`, corrección `fe4eceb`).
S1.2 `docs/TERMINAL_COMPATIBILITY.md:464` deja de decir "no multiple image chunks".
S1.3 `docs/TERMINAL_COMPATIBILITY.md:432` y `odd/tasks/astraterm-post-1.0.md:19-21`
    (S1.5) dejan de afirmar que las paletas HLS de sixel devuelven `Unsupported`: la
    decodificación HLS existe (`crates/terminal/src/image_decode.rs:934-1000`) y está
    cubierta por `sixel_hls_palette_paints_the_encoded_colours`,
    `sixel_hls_lightness_is_the_grey_ramp` y
    `sixel_hls_hue_matches_the_rgb_form_of_the_same_colour` (`:1340`, `:1355`, `:1367`).
    El documento es el que está mal, no el código.
S1.4 `docs/TERMINAL_COMPATIBILITY.md:462-463` describe la colocación de kitty como
    "ignorada" nombrando la razón real: no hay modelo de placement, no que el decoder la
    descarte.
S1.5 La corrección no toca ningún archivo de `crates/`: es documentación y no cambia
    comportamiento.

S2. **La cabecera de kitty se parsea entera y las claves desconocidas se rechazan.**

S2.1 Hoy `parse_kitty_header` acepta en silencio cualquier clave que no conozca: el brazo
    `_ => {}` de `crates/terminal/src/image_decode.rs:675-678` se traga `c`, `r`, `x`,
    `y`, `X`, `Y`, `z`, `p`, `q`, `C`, `I`, `t`, `U`, `S`, `O` y cualquier clave
    inventada. Tras este slice, cada clave que el decoder entienda se parsea a un campo
    tipado y una clave fuera de la lista blanca devuelve `DecodeError::Unsupported`.
S2.2 El parseo conserva lo que hoy funciona sin cambio observable: `a=T`/`a=t` con
    `f=100`/`f=24`/`f=32`, `i=`, `m=`, `s=` y `v=` siguen produciendo el mismo
    `DecodedImage` para la misma secuencia.
S2.3 Un valor de clave conocido pero inválido (`z=abc`, `c=-1`) devuelve
    `DecodeError::Malformed` con una razón propia, nunca `Unsupported`.
S2.4 Existe una prueba que fija el rechazo de una clave desconocida y otra que fija que
    `z=`, `p=`, `c=` y `r=` ya no se ignoran en silencio sino que llegan al modelo (S3,
    S4); el número de acciones aceptadas no crece en este slice.

S3. **Una imagen subida una vez se puede colocar varias veces, y se puede borrar.**

S3.1 `ImagePlacement` (`crates/terminal/src/image.rs:467-482`) identifica la imagen con
    el `i=` de kitty además de su ancla, y conserva el `p=` de placement. Hoy `i=` muere
    en el decoder (`crates/terminal/src/image_decode.rs:271-274`) y `SessionImages`
    (`crates/app/src/ui.rs:2208-2229`) mantiene dos vectores emparejados por índice con
    un contador privado `next_id`, de modo que la misma imagen puesta dos veces crea dos
    texturas independientes.
S3.2 Un `a=p` con un `i=` ya recibido dibuja una colocación nueva **sin volver a
    decodificar el píxel**: la textura se reutiliza y solo se crea un placement.
S3.3 Un `a=t` con un `i=` ya existente **reemplaza** los píxeles de esa imagen, como pide
    el protocolo, y conserva sus placements vivos.
S3.4 Un `a=p` con un `i=` desconocido se descarta con `DecodeError`, no dibuja nada y se
    cuenta; no hay estado a medias.
S3.5 El registro tiene tope: un número máximo de imágenes vivas y el presupuesto de 64
    MiB de hoy (`crates/terminal/src/image.rs:588-592`) se aplica al registro, no a las
    colocaciones. Al excederlo se desaloja la más antigua y se cuenta, como hoy.

S3.6 **Forma del registro.** `ImageStore` deja de ser una lista plana de colocaciones y
    pasa a ser un registro de imágenes: cada entrada tiene su identidad
    (`Option<u32>`), sus bytes contados una vez y una lista ordenada de colocaciones.
    Una entrada sin colocaciones se descarta en el mismo paso que la deja vacía, así que
    el registro nunca contiene una imagen que no se dibuja en ningún sitio.
    `ImagePlacement` pierde el campo `bytes`: los bytes son de la imagen, no de la
    colocación.

S3.7 **El presupuesto cuenta píxeles.** Cinco colocaciones de una imagen de 64 KiB cuestan
    64 KiB, no 320. La evicción sigue siendo por imagen más antigua, y una imagen sola
    mayor que el presupuesto entero se rechaza, como hoy.

S3.8 **El decoder deja de responder con `Option<DecodedImage>`.** `None` ya significa
    «chunk en vuelo» y `a=p` no produce píxeles, así que las dos cosas no caben en el
    mismo valor: `ImageDecoder::decode` devuelve `Decoded::Image` con los píxeles o
    `Decoded::Placement { image_id, hints }`.

S3.9 **`a=p` sin `i=` es `Malformed`.** Con un `i=` que el registro no conoce, la
    aplicación descarta la colocación y la cuenta: no se crea estado a medias y no se
    dibuja nada.

S3.10 **Orden.** Las colocaciones de una imagen van en orden de llegada y las imágenes en
    orden de registro; dentro de una imagen, el `z=` decide la capa (D2) y no el orden de
    llegada.

S4. **La geometría de colocación deja de ser implícita.**

S4.1 `c=` y `r=` fijan el tamaño en celdas del placement; `c=0` o `r=0` o su ausencia
    significan automático, y el automático sigue siendo el de hoy: `ceil(px / celda)`
    (`crates/app/src/ui.rs:2093-2105`, `2332-2341`).
S4.2 `x=` e `y=` desplazan el dibujo dentro de la celda ancla en píxeles, y desplazan el
    recorte de origen: con `c=` fijado y una imagen mayor que la caja, se dibuja la
    sub-región correspondiente. El renderer ya lleva `uv: vec4` por instancia
    (`crates/renderer/src/texture.rs:243-246`, `273-280`; `crates/renderer/src/paint.rs`),
    así que este slice compone un uv de origen nuevo con el uv de recorte contra el borde
    del panel que ya calcula `image_rect` (`crates/app/src/ui.rs:2140-2173`).
S4.3 Un placement cuyo recorte de origen quede entero fuera de la imagen se descarta y se
    cuenta; uno parcialmente fuera dibuja la parte visible.
S4.4 El caso que hoy es el único, `c`/`r`/`x`/`y` ausentes, produce exactamente el
    rectángulo y el uv que produce hoy, y hay una prueba que lo fija.

S4.5 **`z=` reparte las imágenes en dos capas y no cambia el caso por defecto.** Sin `z`
    o con `z = 0` la imagen se dibuja bajo el texto, como hasta hoy; con `z > 0` se dibuja
    sobre el texto; con `z < 0` se queda en la capa de abajo, más atrás cuanto más
    negativo. Se elige así, y no con el `0` arriba, porque el `z` ausente es el caso de
    todas las imágenes que hoy ya funcionan: invertirlo las traería todas al frente de
    golpe.

S4.6 **Orden de pintado:** quads (fondo), imágenes de la capa de abajo ordenadas por `z`
    ascendente, glifos, imágenes de la capa de arriba ordenadas por `z` ascendente. El
    orden dentro de una capa lo fija `z` y no la llegada (S3.10).

S4.7 **El renderer no necesita un pipeline nuevo**, solo un segundo destino: el escenario
    lleva las imágenes de la capa de arriba en su propia lista y el pase las dibuja
    después de los glifos. Si sale más caro que eso, es señal de que el diseño se torció.

S4.8 Una imagen de la capa de arriba se pinta después de los glifos y una de la capa de
    abajo antes, y hay una prueba por cada lado. Dos imágenes de la misma capa con `z`
    distinto se pintan de menor a mayor.

S4.9 El recorte de origen de S4.2 se compone con el recorte contra el borde del panel que
    ya calcula `image_rect`: primero se recorta la fuente contra la imagen, luego el
    resultado contra la rejilla. Una imagen cuyo recorte de origen cae entero fuera de la
    imagen se descarta y se cuenta (S4.3).

S5. **Las acciones de control de kitty se atienden o se rechazan con respuesta.**

S5.1 `a=q` (query) responde por el PTY. Para eso hace falta un camino de escritura desde
    el escáner hacia el proceso, que hoy no existe: `crates/terminal/src/engine.rs:283-320`
    solo lee. La respuesta depende del **payload adjunto**, nunca del registro: `OK` si el
    payload se decodificaría y `EINVAL:invalid image data` si no. Es el probe con el que
    cualquier cliente decide si el terminal habla el protocolo, así que contestar por el
    `i=` almacenado haría que un cliente correcto concluyera que no lo hablamos.
S5.2 `a=d` (delete) borra las colocaciones que selecciona su `d=` y su `i=`, y la imagen
    si ya no le queda ninguna colocación. Qué pasa con el ancla de una colocación borrada
    lo decide D2.
S5.3 `a=q` con `q=1` o `q=2` no responde nada, según el nivel de silencio.
S5.4 Una acción que este slice no atienda sigue devolviendo `DecodeError::Unsupported`,
    como hoy, y la lista de acciones rechazadas queda en la documentación.
S5.5 Ninguna respuesta al PTY puede intercalarse dentro de otra respuesta ni reordenar el
    flujo del programa: si el orden no se puede garantizar, la acción no se implementa.

S5.6 **El canal de respuesta está acotado**, que es la condición con la que se autorizó
    (D3). Como mucho **8 respuestas por llamada de `intake`**, de **512 bytes** cada una, y
    las que no caben se descartan y se cuentan. La respuesta se construye solo con el `i=`
    numérico y una palabra fija: nada del payload del programa llega a sus bytes.
    `SessionImages` no conoce el PTY: `intake` devuelve las respuestas y el llamador las
    escribe, para que el único punto que escribe en el proceso sea el que ya escribe.

S5.7 **`a=d` soporta dos selectores y rechaza el resto.** `d=a` borra todas las imágenes
    registradas y `d=i` las que nombra su `i=`; `d=p`, `d=c`, `d=x`, `d=y` y `d=z` siguen
    devolviendo `Unsupported` (S5.4), porque seleccionar por colocación, celda o capa
    exige un criterio de coincidencia que este slice no define.

S5.8 **El borrado es inmediato en todo el búfer** (D4): desaparece la colocación que esté
    en pantalla y la que esté en el historial. Una imagen que se queda sin colocaciones se
    descarta del registro y libera sus píxeles; las anclas borradas se cuentan, no se
    olvidan.

S5.9 **Sin `d=`, `a=d` borra lo que nombre su `i=`; solo el `d=a` explícito borra todo.**
    Es una desviación deliberada de kitty, que por defecto borra todas: aquí el caso
    destructivo hay que decirlo. Un `a=d,i=5` sin `d=` borra la imagen 5, no el catálogo
    entero.

S6. **Animación fuera de alcance.**

S6.1 `a=f` (transmitir cuadros), `a=a` (control de animación), `X=`/`Y=` sobre una imagen
    animada y el almacenamiento de varios cuadros por `i=` **no se implementan** en esta
    feature. Siguen devolviendo `Unsupported` (S5.4) y la documentación lo dice.
S6.2 El placeholders Unicode (`U=1`) tampoco: un placement sigue siendo una colocación
    anclada a una celda, no un carácter de la rejilla.

S7. **Versionado y entrega.**

S7.1 S1 es una corrección de documentación sin cambio de contrato: PATCH.
S7.2 S2 en adelante cambia lo que el decoder acepta: la feature entera es un MINOR.
    El número exacto y si se entrega como uno o como varios bumps lo decide D6.
S7.3 Cada bump actualiza `Cargo.toml`, `PKGBUILD`, la prueba de `cli.rs` y `CHANGELOG.md`,
    en ese orden, y la suite pasa antes de cada commit.
S7.4 `cargo test --workspace`, `cargo clippy --workspace --all-targets` y
    `cargo fmt --check` quedan limpios al cerrar cada slice.

S9. **Fidelidad de colocación y transmisión**, hallada con un cliente real (`rsille`, L16).
    Este bloque corrige lo que la primera implementación interpretó mal; no adelanta
    funciones de S6.

S9.1 `a=t` **transmite sin dibujar** y `a=T` transmite y dibuja. Un `a=t` deja la imagen
    registrada, sin ninguna colocación, disponible para un `a=p` posterior; no crea
    colocación y no cuenta como ancla. Hoy las dos acciones dibujan, así que un cliente
    que transmite y luego coloca pinta la imagen dos veces, una de ellas en el cursor.

S9.2 **El registro admite imágenes sin colocaciones.** Se conservan hasta que un `a=d` las
    borre o el presupuesto las desaloje. Las reglas por línea (`remove_before`,
    `retain_anchored`, pantalla alternativa, resize) no las tocan, porque no tienen ancla
    que perder; una imagen que *pierde* su última colocación por una de esas reglas sí se
    descarta, como hoy.

S9.3 Al hacer sitio, las imágenes **sin colocaciones se desalojan antes** que las que se
    dibujan: son las que menos valor tienen para el usuario que mira la pantalla.

S9.4 `c=` y `r=` **escalan** la imagen a esa caja conservando la proporción. Con una sola de
    las dos, la otra se deduce del aspecto de la imagen. Con las dos, la imagen se escala
    para caber y se centra en la caja (letterbox/pillarbox), sin deformarla. No recortan:
    hoy recortan, que es lo contrario de lo que pide el protocolo.

S9.5 `x`, `y`, `w` y `h` son el **rectángulo de origen** en píxeles, intersectado con la
    imagen; `X` e `Y` son el desplazamiento en píxeles **dentro de la celda ancla** y deben
    caber en una celda. El uv de origen sale solo de ese rectángulo y se compone con el
    recorte contra el borde del panel. Hoy `x`/`y` se usan como desplazamiento de celda
    (`X`/`Y`) y `w`/`h` se rechazan por no estar en la lista blanca.

S9.6 `d=a` y `d=A` borran todas las imágenes; `d=i` y `d=I` borran la que nombra su `i=`.
    La diferencia minúscula/mayúscula de kitty (conservar los datos frente a liberarlos) no
    se replica: aquí el borrado libera siempre, como decidió D4.

S9.7 El caso sin ninguna de estas claves dibuja exactamente donde dibuja hoy, y hay una
    prueba que lo fija: es la garantía de que la corrección no mueve lo que ya funcionaba.

S10. **La forma real de un transfer troceado**, comprobada con un cliente real (L18).

S10.1 **Solo el primer chunk lleva la cabecera completa, `i=` incluido.** Los siguientes
    llevan `m` y opcionalmente `q` y nada más. Un decoder que exija `i=` en cada chunk
    rechaza toda transferencia que un cliente envíe, y el síntoma no es un error visible
    sino una imagen que nunca llega.
S10.2 Un `m=1` sin `i=` se añade al **transfer en vuelo**; un `m=0` explícito sin `i=` lo
    cierra. Un `m=1` sin id y sin transfer en vuelo es `Malformed`.
S10.3 Un mensaje **sin `m`** nunca se empalma con un transfer ajeno: es una imagen suelta.
    Esa distinción es lo que mantiene la garantía de que un transfer abandonado no se traga
    la imagen siguiente.
S10.4 Las pruebas de troceado cubren las dos formas: la del protocolo (id solo en el primer
    chunk) y la que repite `i=` en todos, que sigue siendo válida.

S11. **Anclaje en el punto del flujo** (L19).

S11.1 Cada secuencia de imagen se ancla al cursor vigente **en el punto del flujo donde
    aparece**, no al del final del lote leído. Un cliente que guarda el cursor, lo mueve,
    dibuja y lo restaura —lo que hace cualquiera que dibuje en una celda concreta— tiene
    que ver la imagen donde movió el cursor. Hoy todos los mensajes de un mismo `read`
    comparten la posición final, así que la imagen queda pegada al cursor del prompt.

S11.2 El escáner registra con cada mensaje el **desplazamiento** en el que apareció dentro
    del flujo de texto que se entrega al parser.

S11.3 El motor alimenta el parser por tramos: texto hasta el desplazamiento, instantánea
    del cursor, siguiente tramo, y el resto al final. Reusa la estructura que ya usa para
    las marcas `OSC 133`, que existen exactamente por este mismo problema.

S11.4 Un lote con una sola imagen y sin cambios de cursor dibuja donde dibujaba, y hay una
    prueba que lo fija.

S11.5 **Un bloque de salida sincronizada (`CSI ? 2026 h`) no puede cegar el ancla.** El
    core difiere la rejilla mientras el bloque está abierto, así que `grid().cursor` sigue
    apuntando al inicio del bloque: exactamente lo que hace un cliente que envuelve su
    fotograma en `?2026h` y luego guarda, mueve, dibuja y restaura. Antes de tomar la
    instantánea, el motor cierra el bloque (`?2026l`), lee el cursor y lo reabre (`?2026h`),
    de modo que la aplicación conserva su semántica de fotograma. El coste es un commit a
    mitad de fotograma cuando hay una imagen en juego; el beneficio es que la imagen cae
    donde el programa la pidió.

S12. **El movimiento del ratón se reenvía** (L21).

S12.1 Cuando la aplicación pide eventos de ratón, el terminal reenvía también el
    movimiento como evento, con el botón que esté pulsado. Hoy solo se reenvían pulsación y
    liberación (`encode_mouse` se llama únicamente desde el manejador de `MouseInput`), así
    que un programa que dibuja algo arrastrable —la mascota de `rsille`, el selector de un
    TUI— recibe el clic y nunca el arrastre.
S12.2 Con cualquier-movimiento (`CSI ? 1003 h`) se reenvía siempre; con arrastre
    (`CSI ? 1002 h`) solo mientras hay un botón pulsado; con el modo de solo clic
    (`CSI ? 1000 h`) no se reenvía movimiento.
S12.3 No inunda: se emite cuando el cursor **cambia de celda**, no en cada píxel.
S12.4 Con `Shift` pulsado no se reenvía nada: es la vía de escape para seleccionar texto
    mientras la aplicación captura el ratón, igual que en el clic.

## Decisiones abiertas

Ninguna de estas la puede tomar el agente: cambian contrato, seguridad o alcance.

D1. **Alcance real.** La brecha completa son cuatro slices de código en tres crates y un
    camino de escritura al PTY que no existe. La alternativa honesta es cerrar solo S1+S2:
    documentación veraz y claves desconocidas rechazadas en vez de ignoradas. Es un día de
    trabajo frente a varias semanas, y no deja al usuario con una promesa a medias.
    **Resuelta por el usuario (L6): cierre mínimo.** L10 amplía el trabajo a T3a y T3b en
    ese orden; no reabre D1 para T4 ni T5.
D2. **`z=` y el orden de pintado.** El pipeline pinta en orden fijo: quads, imágenes,
    glifos (`crates/renderer/src/lib.rs:14-17`). `z` negativo (bajo el texto, sobre el
    fondo) encaja sin tocar el renderer; `z` positivo (imagen sobre el texto) exige partir
    las imágenes en dos capas y ordenar dentro de cada una.
    **Resuelta por el usuario: se soportan los dos signos.** El pase de imágenes se parte
    en dos capas y cada una se ordena por `z`.
D3. **El camino de respuesta al PTY.** Para `a=q` hay que escribir en el proceso, y ese es
    el único punto de esta feature con riesgo de seguridad real (inyección de bytes en un
    PTY ajeno). **Resuelta por el usuario: se implementa**, con un canal dedicado del
    escáner al escritor, tope de tamaño y tope de frecuencia, y solo respuestas de estado.
D4. **`a=d` frente al modelo de anclaje.** Hoy nada borra una imagen: solo hay evicción
    FIFO y descarte cuando la línea desaparece (`crates/terminal/src/image.rs:543-580`).
    **Resuelta por el usuario: borrado inmediato en todo el búfer**, historial incluido, y
    la imagen y sus píxeles se liberan cuando no le queda ninguna colocación. Si el usuario
    hace scroll atrás, la imagen ya no está: el programa es dueño de lo que dibujó.
D5. **Reutilización de `i=` y compatibilidad.** Hoy `next_id` es monotónico y nunca se
    reutiliza (`crates/app/src/ui.rs:2216-2218`). Adoptar el `i=` del programa cambia esa
    invariante. **Resuelta por la spec, no por el usuario:** `i=` pasa a ser la identidad
    del registro (S3.1) y `next_id` sigue siendo lo que ya es, la clave de textura, que es
    otro concepto y no cambia. El registro nuevo no hereda `next_id`.
D6. **Entrega.** ¿Un MINOR con los cuatro slices, o PATCH por slice con S2 como primer
    corte y S3/S4/S5 en un segundo? Un MINOR con todo supera con holgura el tamaño de
    revisión cómodo (~400 líneas por slice) y obliga a chained PRs.
D7. **¿Y los otros dos protocolos?** Este documento solo habla de kitty. iTerm2 y sixel
    tienen la misma clase de brecha (`name=`, `width=`, `height=` parseados e ignorados)
    y no entran aquí.

## Tasks

| ID | Spec | Qué se hace | Route | Commit |
|---|---|---|---|---|
| T1 | S1 | Corregir las afirmaciones falsas de `docs/TERMINAL_COMPATIBILITY.md`, `docs/SECURITY.md` y `astraterm-post-1.0.md` (chunks `m=1`, HLS sixel y colación kitty) | inline | sin commitear |
| T2 | S2 | Lista blanca de claves, `t=`/`U=`/`q=` validados y `Malformed` con la clave en la razón | inline | sin commitear |
| T3a | S3.1 | `PlacementHints` tipado en el decoder: `i=`, `c=`, `r=`, `x=`, `y=`, `z=` y `p=` llegan al `DecodedImage`; sin cambio de dibujo | inline | sin commitear |
| T3b-1 | S3.1, S3.3 | Identidad `i=` en el ancla y reemplazo de píxeles al reenviar el mismo `i=`, con el conteo del rebuild corregido | worker | sin commitear |
| T3b-2 | S3.2, S3.4–S3.10 | Registro de imágenes con varias colocaciones, `a=p` y el tope de número de imágenes que faltaba | worker + padre | sin commitear |
| T4 | S4 | `c`/`r`/`x`/`y`, recorte de origen compuesto con el de panel, `z` en dos capas y prueba del caso actual | worker | sin commitear |
| T5 | S5 | `a=d` con borrado inmediato en todo el búfer y `a=q` con la cola de respuestas acotada | worker | sin commitear |
| T7 | S9 | `a=t` sin dibujar, registro sin colocaciones, `c`/`r` escalando, `x`/`y`/`w`/`h` como rectángulo de origen y `d=` en mayúscula | worker | sin commitear |
| T8 | S10 | Anclaje en el punto del flujo con desplazamiento absoluto | worker + padre | sin commitear |
| T9 | S11 | Anclaje bajo salida sincronizada: cerrar el bloque para leer el cursor | padre | sin commitear |
| T10 | S12 | Reenvío del movimiento del ratón para arrastrar | worker | sin commitear |
| T6 | S7 | Bump, `CHANGELOG.md` y cierre de documentación | inline | pendiente |

Todos los slices de código están cerrados. Queda T6 (versionado y `CHANGELOG.md`, S7), que es
entrega y no implementación: el árbol está **sin commitear** a propósito, y decidir cuándo se
commitea, con qué número de versión y si se publica no es del agente.

## Log

L1 (pedido del usuario, verbatim):
"Actualmente estamos manejando el alacritty protocol, es posible implementar Kitty graphics
protocol. Solo pregunto no hagas codigo"

L2 (pedido del usuario, verbatim):
"Hazlo."

L2.1 Responde a esta oferta del agente, verbatim:
"Si quieres, el siguiente paso lógico es que redacte la especificación de la brecha como
tarea ODD (alcance, decisiones abiertas como z-order y semántica de `a=d` frente al modelo
de anclaje, y orden de entrega en slices revisables). No lo hago hasta que lo confirmes."

L3 (corrección del punto de partida, evidencia):
No existe un "Alacritty graphics protocol". Alacritty no define protocolo de imágenes y
`alacritty_terminal` 0.26 no parsea ninguno; por eso el proyecto captura imágenes antes del
parser VT (`crates/terminal/src/image.rs:12-18`). Lo implementado son tres protocolos
distintos y kitty graphics ya está **parcialmente** implementado.

L4 (evidencia de la brecha, `path:line`):
- `crates/terminal/src/image_decode.rs:673-678` — `a=T`/`a=t` aceptadas; cualquier otra
  acción devuelve `Unsupported`; toda clave desconocida cae en `_ => {}`.
- `crates/terminal/src/image_decode.rs:620-651` — formatos aceptados: 100, 24, 32.
- `crates/terminal/src/image_decode.rs:271-320`, `496-556` — chunks por `i=`, 4 en vuelo.
- `crates/terminal/src/image.rs:467-482` — `ImagePlacement` sin id, sin z, sin rect de
  origen.
- `crates/app/src/ui.rs:2208-2229`, `2332-2341` — dos vectores emparejados por índice,
  ancla solo desde el cursor.
- `crates/renderer/src/texture.rs:243-246`, `273-280` — `uv: vec4` por instancia: el
  renderer ya soporta sub-rect, no hay bloqueo ahí.
- `crates/terminal/src/engine.rs:283-320` — el escáner solo lee; no hay camino de
  respuesta al PTY.
- `docs/TERMINAL_COMPATIBILITY.md:430`, `:432`, `:464` — afirmaciones desactualizadas;
  las tres contradicen una prueba que ya existe en el árbol (chunks `m=1`: `e649cc5`,
  `fe4eceb`; HLS sixel: `image_decode.rs:1340-1377`).

L5 (base):
- Rama `main`, versión en el árbol 1.4.0, 801 tests según `astraterm-backlog.md`.
- Entrada de backlog relacionada: `odd/tasks/astraterm-backlog.md:422-436` (B23), que es
  sobre **enviar** una imagen al pegar, no sobre recibir ni colocar.

L6 (decisión del usuario, verbatim de la respuesta a D1):
"Cierre mínimo: T1 + T2"

L7 (cierre de T1, evidencia):
- `docs/TERMINAL_COMPATIBILITY.md:430` deja de negar `m=1` y enumera las claves que el
  decoder valida y las que rechaza; `:432` deja de negar HLS sixel; el punto de
  colocación kitty ahora dice que no hay modelo de placement, no que el decoder la
  descarte; desaparece la frase "no multiple image chunks".
- `docs/SECURITY.md:173` afirmaba lo mismo que la tabla de compatibilidad (chunks y HLS
  «refused»). Corregido, y añadido lo nuevo de T2.
- `odd/tasks/astraterm-post-1.0.md` S1.5: anotada la corrección con las tres pruebas que
  cubren HLS, sin reescribir lo que se especificó entonces.
- Solo documentación: ningún archivo de `crates/` cambia por T1.

L8 (cierre de T2, evidencia):
- Rojo medido antes de tocar código: 104 pasan y 3 fallan —
  `kitty_unknown_header_key_is_refused`,
  `kitty_known_key_with_a_bad_value_is_malformed_with_its_own_reason` y
  `kitty_transport_and_unicode_placeholder_are_refused` devolvían `Ok(DecodedImage)`.
- `parse_kitty_header` pasa de un catch-all a una lista blanca: `t=` acepta solo `d`
  (fichero, fichero temporal y memoria compartida se rechazan), `U=1` se rechaza
  (S6.2), `q=` se acota a 0/1/2, `z=` es el único campo con signo, una clave
  desconocida devuelve `Unsupported` y un valor que no parsea devuelve
  `Malformed("kitty <clave>")`. `kitty_placement_hints_are_accepted_and_change_nothing`
  fija lo que no cambia: los hints siguen sin alterar los píxeles.
- Verde: 107 pruebas en la lib del crate, **805 en el workspace**, `cargo clippy
  --workspace --all-targets` sin advertencias.
- `cargo fmt --check` **no** está limpio en este árbol, pero el drift es previo y está en
  ocho archivos ajenos a este slice (`crates/renderer`, `crates/settings-ui` y
  `crates/terminal/tests/scanner_properties.rs`); `image_decode.rs` sí queda limpio.
  Rezagar el árbol entero es un cambio aparte, no parte de S1 ni S2.
- `tests::spawns_a_process_and_reads_its_output` (`crates/pty/src/lib.rs:751`) falló en la
  primera pasada bajo la carga de la suite completa y pasa aislado y en la segunda
  pasada: es un flake de temporización, no una regresión de este cambio.

L9 (cierre de T3a, evidencia):
- Rojo medido antes de tocar código: dos pruebas nuevas no compilaban —
  `image.image_id` y `image.hints` no existían — y, ya tipadas, las dos pruebas de
  chunks comparadas contra una transferencia única se pusieron en rojo porque la
  imagen troceada empezó a llevar su `i=`.
- `PlacementHints` (`columns`, `rows`, `x`, `y`, `z`, `placement_id`) viaja en
  `DecodedImage`; `parse_kitty_header` deja de descartar `c`, `r`, `x`, `y`, `p` y `z`.
  `c=0` y `r=0` se normalizan a `None` (automático), no a una caja de cero celdas.
  El transfer por chunks guarda los hints del primer chunk, que es el único que los
  lleva.
- `X`, `Y`, `C`, `I`, `S`, `O`, `H`, `V` siguen validados y descartados: son animación
  y origen de cuadro (S6.1), fuera de alcance.
- Verde: 109 pruebas en la lib del crate, sin cambio de dibujo ni de `crates/app`; **807
  en el workspace**, clippy sin advertencias y `image_decode.rs` limpio de `fmt`.
- T3 se parte en T3a (cerrado) y T3b (registro por `i=` y `a=p`), porque juntos no
  caben en un slice revisable: T3b mueve el modelo de anclaje de `crates/app`.

L10 (pedido del usuario, verbatim):
"Continua"

L10.1 Lectura aplicada: continuar con el trabajo pendiente de este documento. Se ejecuta
T3a, que no depende de ninguna decisión abierta, y el trabajo se detiene antes de T5, que
sí las necesita (D3 y D4).

L11 (cierre de T3b-1, evidencia):
- Rojo medido antes de tocar código por el worker:
  `the_same_image_id_replaces_its_pixels_instead_of_adding_an_anchor` fallaba con
  `left: 1 right: 0` en la comprobación de que el reenvío no ancla una segunda imagen.
- Segundo rojo, ganado a propósito: restaurando el `rebuild` anterior, la prueba nueva del
  presupuesto falla en `debug_assert_eq!(store.len(), images.len())` con `left: 2 right: 3`
  — exactamente la desalineación que `rebuild` no veía porque solo comparaba longitudes.
- `AnchoredImage` lleva `image_id: Option<u32>`; `insert` conserva su firma de dos
  argumentos y delega en `insert_identified`; `replace_pixels` cambia los píxeles de la
  imagen que el `i=` nombra, renueva la clave de textura y no mueve el ancla; `rebuild`
  ahora cuenta y descarta por el frente cuando el total crece.
- Desviación deliberada del diseño, aceptada: `replace_pixels` rechaza el reemplazo si los
  píxeles nuevos por sí solos exceden el presupuesto. Sin esa guarda, el store rechazaría
  la colocación durante el rebuild, la evicción se comería otra ancla y cada colocación
  quedaría emparejada con píxeles ajenos desde el índice del reemplazo; el
  `debug_assert_eq!` no lo vería porque las longitudes siguen coincidiendo.
- Verde: **810 tests** en el workspace, clippy sin advertencias, `ui.rs` sin diffs nuevos
  de `fmt`.
- Límite conocido: un reemplazo que crezca mucho puede hacer que el rebuild evicte por el
  frente el propio ancla reemplazada. Se cuenta en `dropped_anchors`, no ocurre en
  silencio.

L12 (cierre de T3b-2, evidencia):
- `ImageStore` es un registro de imágenes (`StoredImage { image_id, bytes, placements }`),
  el presupuesto cuenta píxeles una vez por imagen y `ImagePlacement` perdió `bytes`. El
  decoder devuelve `Decoded::Image` o `Decoded::Placement`, y `a=p` llega a la app sin
  decodificar píxeles. `items()` conservó su firma aplanando imágenes × colocaciones, que
  es lo que evitó reescribir medio `crates/app`.
- La prueba de integración `store_evicts_the_oldest_and_follows_the_grid` estaba fuera de
  las superficies del worker y rompía con el modelo nuevo. Se amplió la superficie y se
  reescribió a la API de registro **conservando y ampliando** sus tres casos: evicción de
  la imagen más antigua con todas sus colocaciones, desalojo observable en el registro, y
  `remove_before`/`retain_anchored` siguiendo la rejilla.
- **Dos defectos que la verificación del padre destapó, ambos corregidos con rojo antes
  del arreglo:**
  1. `replace_pixels` calculaba `self.images[index - evicted]`. Cuando el reemplazo
     engordaba el ancla más antigua lo bastante para que el presupuesto la desalojara,
     `index` valía 0 y `evicted` 1: `attempt to subtract with overflow`, es decir un
     programa que reenvía su imagen vieja con más píxeles tumbaba el terminal. Rojo
     reproducido, hoy guardado con `index >= evicted`.
  2. Faltaba el tope de número de imágenes de S3.5. No es cosmético: el presupuesto cuenta
     bytes de píxeles, así que 16 millones de imágenes de 1x1 caben «en 64 MiB» mientras la
     estructura del registro ocupa más de un giga. `MAX_IMAGES = 256`, evictando por el
     frente como cualquier otro límite, con prueba.
- Verde: 824 tests en el workspace, clippy sin advertencias, sin diffs de `fmt` en los
  cuatro archivos del slice.
- Nota: `decode()` libre ya no convierte un `m=1` en `Malformed`, sino en `Ok(None)`, como
  pide S3.8. No tiene llamadores de producción.

L13 (cierre de T4, evidencia):
- Rojo medido antes de implementar: cinco pruebas de la app en rojo (`(2,2)` frente a
  `(3,1)` en la caja de celdas, `Rect{x:10,y:20}` frente a `x:14,y:28` en el desplazamiento,
  `Some(..)` frente a `None` en la ventana de origen fuera, `[3,1,2]` frente a `[1,3]` en el
  reparto de capas) y doce errores de compilación en el renderer (sin `above_start`, sin
  `push_image_above`, sin `paint_order`).
- El caso sin hints se fija con rect `(10,20,80,64)` y uv `[0,0,10/13,1]` para una imagen
  de 100x50 en 10x4 celdas: es S4.4 y es la garantía de que nada de lo que hoy funciona
  cambió de sitio.
- Verde: **834 tests** en el workspace, clippy sin advertencias, `fmt` exactamente en la
  línea base por archivo (el renderer arrastraba 22 diffs previos y no crecieron).
- Desviaciones sancionadas: el escenario lleva un índice (`above_start`) en vez de una
  segunda lista, para que los resúmenes de daño y la caché de texturas sigan viendo las dos
  capas; `place()` recibe los hints para que un `a=p` pueda traer `z=`; S4.3 se cuenta en
  `intake` y no en `retain`, que no tiene píxeles ni métricas con las que medir.
- Límites conocidos: (a) una misma imagen con una colocación en `z>0` y otra en `z<=0`
  dentro del mismo panel se dibuja entera en un solo lado, porque el pase parte el búfer por
  textura y no por instancia; la imagen no se pierde, se coloca en la capa equivocada
  (documentado en `docs/TERMINAL_COMPATIBILITY.md`); (b) la ventana de origen se mide con
  las métricas de celda actuales, así que una imagen que sobreviva a un cambio de fuente
  puede quedar recortada donde antes se escalaba entera; arreglarlo exige guardar la caja
  de celdas natural en la colocación, un campo que este slice no autorizaba; (c) el reparto
  del búfer de instancias no tiene prueba con GPU: lo que se prueba es `paint_order`, que
  es la única fuente de la secuencia de pases.

L14 (cierre de T5, evidencia):
- Rojo antes de implementar: en el decoder, ocho errores de compilación por los tipos
  ausentes (`DeleteSelector`, `Decoded::Query`, `Decoded::Delete`); en la app, catorce, entre
  ellos `non-exhaustive patterns` en el `intake` de producción, que es el que garantiza que
  las dos variantes nuevas se atienden y no se caen por un `_`.
- Verde: **846 tests** en el workspace, clippy sin advertencias, `fmt` exactamente en la
  línea base.
- El camino de escritura, que es lo que se revisó primero: `Application::intake_images`
  recoge las respuestas por sesión dentro del bucle y, al salir, llama a
  `SessionManager::reply` → `Session::write_urgent` → `PtyHandle::write_blocking`, que ya
  era el camino de las respuestas del PTY en `pump`. Sin canal nuevo, sin hilo nuevo, sin
  tocar `crates/pty`. La respuesta se construye con `format!` sobre un `u32` y las palabras
  `OK`/`ENOENT`: ningún byte del payload entra ahí, y hay prueba con un payload que lleva
  `;`, `ESC` y texto.
- Decisiones del slice, por si se revisan: el descarte de respuestas tiene contador propio
  (`dropped_replies`) y no se suma a `dropped`, porque `dropped` cuenta anclas y una
  respuesta que no cupo no es un ancla. `MAX_REPLY_BYTES = 512` no es alcanzable con el
  formato fijo actual, así que está acotado por construcción y no por prueba; hacerlo
  probable exigiría una respuesta de longitud variable, que S5.6 prohíbe.
- Límite honesto: no hubo comprobación diferencial contra el árbol previo porque T2–T4
  siguen sin commitear y no hay instantánea con la que comparar. Los únicos resultados que
  cambian son `a=q` y `a=d`, y `d=` sobre una transferencia sigue rechazado, con prueba.
- El orden de las respuestas no depende de un candado sino de la construcción: cada
  respuesta es un mensaje de la FIFO acotada de entrada, consumida por el hilo de escritura
  que hace `write_all` + `flush` por mensaje, así que dos respuestas no pueden intercalarse
  ni colarse dentro de una pulsación.

L15 (defecto de `a=q` encontrado con un cliente real, `rsille`):
- Síntoma reportado: `failed to detect terminal graphics protocol or cell pixel size;
  terminal advertised neither Kitty graphics nor Sixel`.
- El binario de `rsille` envía el probe del spec tal cual (offset 5968482 del ejecutable):
  `ESC _ G a=q,i=<id>,s=1,v=1,f=24,t=d;AAAA ESC \`, es decir una imagen RGB de 1x1 válida.
  `a=q` significa «intenta cargar esto y responde OK o un error, sin almacenarlo», pero
  `answer_query` miraba si el `i=` estaba **registrado** y contestaba `ENOENT`. Para el
  cliente eso es «este terminal no habla kitty».
- El tamaño de celda **sí** se reportaba: `crates/pty/src/lib.rs:552` pone
  `pixel_width`/`pixel_height` en el `PtySize`. Mi primer diagnóstico buscó `ws_xpixel` y
  no lo encontró porque el crate usa `portable-pty`; la mitad del mensaje de error que
  sobraba era del cliente, no nuestra.
- Arreglo: `Decoded::Query` lleva `loaded: bool`, que es el resultado de decodificar el
  payload y tirarlo, y la app responde `OK` o `EINVAL:invalid image data` con ese valor.
  Se sustituyeron las pruebas que fijaban la semántica equivocada (`ENOENT` por id
  desconocido) por las que fijan la correcta.
- Nota de proceso: aquí implementé antes de escribir la prueba, así que **no hubo rojo
  observado**; lo que sí es seguro es que las aserciones nuevas no podían pasar con el
  código anterior (contestaba `ENOENT`, o nada en el binario instalado).

L16 (por qué la mascota de `rsille` no aparece, con evidencia del binario):
- Fragmentos extraídos del ejecutable: `a=t,f=32,t=d,i=`, `a=p,i=`, `a=q,i=`, `a=d,d=i,i=`,
  `a=d,d=I,i=`, `q=2`, `,c=`, `,r=`. Ningún `f=100`, ningún `U=1`: los 31 `ESC P` del
  binario son el camino sixel.
- Es decir: transmite con `a=t` (que en kitty **no dibuja**), coloca con `a=p`, y borra
  por id. Con el binario instalado, `a=p` no existe, así que no se pinta nada.
- De ahí S9: `a=t` dibujando, `c`/`r` recortando, `x`/`y` con el papel de `X`/`Y`, `w`/`h`
  rechazadas y `d=I` rechazada son cinco desviaciones que un cliente real usa el primer
  día. Se abren como T7.
- El tamaño de celda no era el problema: `crates/pty/src/lib.rs:552` ya publica
  `pixel_width`/`pixel_height` en el `PtySize`.

L17 (cierre de T7, evidencia):
- `PlacementHints` gana `width`/`height` (`w=`/`h=`) y `offset_x`/`offset_y` (`X=`/`Y=`),
  y `x`/`y` quedan como origen del rectángulo de origen. `DecodedImage.display` separa
  `a=T` de `a=t`, también en transfers troceados. `d=A` y `d=I` se aceptan.
- El registro admite imágenes sin colocación (`ImageStore::store`) y las desaloja **antes**
  que las visibles cuando hay que hacer sitio. `retain_anchored` distingue la que ya tenía
  cero colocaciones (sobrevive) de la que pierde la última (se va).
- `image_rect` se parte en dos ramas: caja nombrada (escala y centra) y caja automática
  (las reglas de siempre, intactas). El uv sale solo del rectángulo de origen y se compone
  con el recorte de panel.
- Verde: **858 tests** en el workspace, clippy sin advertencias, `fmt` sin diffs en los
  cuatro archivos del slice.
- Desviaciones conocidas: (a) un `a=` ausente sigue dibujando, aunque kitty lo lea como `t`;
  cambiarlo afectaba a lo que hoy funciona y se deja documentado en `KittyHeader.display`;
  (b) un `a=t` reenviado con más píxeles bajo presión de presupuesto puede perder el
  reemplazo porque la propia imagen sin colocar es la primera candidata a evicción, y se
  cuenta. (c) no hay prueba de que `a=d,i=` borre una imagen registrada sin colocación;
  queda cubierto por `remove_image` y la prueba del selector en mayúscula.

L18 (por qué la mascota seguía sin aparecer, con captura de bytes reales):
- Se capturaron los bytes que emite el cliente con un PTY propio que contesta al probe
  igual que nosotros: `_Ga=q,i=1,s=1,v=1,f=24,t=d`, luego
  `_Ga=t,f=32,t=d,i=<id>,s=160,v=…`, después **224 chunks `_Gq=2,m=1` y un `_Gq=2,m=0`**,
  y al final `_Ga=p,i=<id>,p=1,z=1000000,X=0,Y=0,C=1,q=2`.
- **Los chunks de continuación no repiten `i=`**, como manda el protocolo: solo llevan `m`
  y `q`. Nuestro decoder exigía `i=` en cada chunk `m=1` y devolvía `Malformed`, así que la
  transferencia nunca se completaba y no había imagen que colocar.
- La razón de que no se detectara antes: **nuestras propias pruebas de troceado repetían
  `i=` en cada chunk**, una suposición que ningún cliente real cumple. Ahora fijan la forma
  del protocolo y conservan la repetida como segundo caso.
- Comprobado en ventana real con captura de pantalla: la mascota aparece.

L19 (por qué la mascota estaba atada al cursor):
- Bytes del cliente, por fotograma: `ESC 7` → `CSI 21;80H` → `a=d,d=I,i=…` → `a=t,…` →
  `a=p,…,C=1` → `ESC 8`. Siete posicionamientos y siete colocaciones en la captura.
- Nuestro motor escanea el lote entero y la app toma `engine.cursor_point()` **una vez**,
  cuando el `ESC 8` ya restauró el cursor: todos los fotogramas se anclaban al cursor del
  prompt. El motor ya resolvía este mismo problema para las marcas `OSC 133`, que se
  registran contra la fila del cursor en el punto del flujo donde aparecen; las imágenes
  no pasaban por ese mecanismo. De ahí S11.
- No es un defecto de la mascota: cualquier cliente que mueva el cursor antes de dibujar
  —incluidos los plugins de imágenes de neovim— caía en lo mismo.

L21 (el ratón no arrastraba, con la mascota de testigo):
- En Foot la mascota se arrastra con el ratón; en Astraterm no. `encode_mouse` ya sabía
  codificar `MouseKind::Motion`, pero se llamaba desde **un solo sitio**: el manejador de
  `WindowEvent::MouseInput`. `CursorMoved` actualizaba la posición para la interfaz y no
  construía ningún evento, así que `CSI ? 1003 h` (cualquier movimiento) nunca llegaba al
  programa: recibía el clic y nunca el arrastre.
- Arreglo (S12): `report_motion` cuelga de `handle_cursor_moved`, la celda sale de
  `pane_at` + `cell_at`, la decisión vive en `motion_report` (1003 siempre, 1002 solo con
  botón, 1000 nunca, `Shift` como escape) y `MotionCell` deduplica por celda para no
  inundar el PTY. El botón pulsado se recuerda al pulsar y se olvida al liberar, al salir
  el puntero y al perder el foco.
- Verde: **871 tests** en el workspace, clippy sin advertencias. El árbol no se pudo probar
  contra `rsille` real desde aquí: la evidencia es la decisión pura, el codificador y las
  pruebas, no una sesión gráfica.

L20 (segunda causa del anclaje: la salida sincronizada):
- Con S11 ya en el binario, la mascota seguía arriba a la izquierda. Reproducido con los
  bytes reales del cliente a través del motor: el ancla salía `(0, 0)` cuando el flujo pedía
  `(20, 79)`.
- Matriz de pruebas sobre el core: `CSI 21;80H` solo mueve; precedido de `CSI ? 2026 h` **no
  mueve nada**. Cerrar el bloque (`?2026l`) **aplica** el estado pendiente y el cursor pasa a
  `(20, 79)`; reabrir después lo mantiene. Es decir, alacritty 0.26 difiere la rejilla
  mientras el bloque está abierto, y el cliente envuelve cada fotograma en uno.
- Arreglo (S11.5): el motor sigue el estado del bloque con los propios bytes que alimenta y,
  antes de cada instantánea con el bloque abierto, cierra, lee y reabre.
- Rojo observado desactivando el arreglo: `left: (0, 0) right: (20, 79)`. Verde después:
  132 pruebas en el crate.
