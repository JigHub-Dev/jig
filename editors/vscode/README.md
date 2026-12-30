# jig para VS Code y Cursor

Primera versión. Habla con jig solo ejecutando el comando `jig` (con `--json`); no toca el socket.

## Instalar desde el código

Hace falta Node 18 o más y jig instalado (`~/.jig/bin/jig`).

```
cd editors/vscode
npm install
npm run compile
npx @vscode/vsce package
code --install-extension jig-0.1.0.vsix     # en Cursor: cursor --install-extension jig-0.1.0.vsix
```

Para probarla sin instalar: abre `editors/vscode` en el editor, `npm run compile` y lanza
`code --extensionDevelopmentPath="$PWD" <carpeta de jig>`.

## Usar

Abre una carpeta de jig (tu carpeta principal o la que imprime `jig start`), o usa `jig: Start task…`.

- **Barra de estado:** carpeta, tarea y número de cambios; al pulsarla abre la vista.
- **Control de código fuente:** «jig: cambios» (abre el diff contra tu base), «jig: conflictos» y «jig: quién trabaja».
- **Por qué esta línea:** pasa el ratón por una línea, o `jig: Why is this line like this?`. `Show change` abre `jig show @N`.
  Las líneas de tu borrador se indican como tales.
- **Órdenes:** `jig: Start task…`, `jig: Land…`, `jig: Sync`, `jig: Release`.

Un conflicto se cierra todavía en la terminal: edita los tramos marcados y `jig resolve <ruta>`.

## Ajustes

| Ajuste | Para qué |
|---|---|
| `jig.path` | ejecutable de jig (`~/.jig/bin/jig`) |
| `jig.agent` | identidad con la que `Start task…` pide carpeta (`vscode`) |
| `jig.project` | proyecto cuando el área de trabajo no es una carpeta de jig |
| `jig.why.hover` | activar o quitar la explicación al pasar el ratón |

La vista se refresca al guardar, al volver a la ventana y con `jig: Refresh`. Los refrescos automáticos usan
`jig status --no-photo`; solo `jig: Refresh` puede dejar una foto (`jig photos`). Con un jig anterior, que no tiene esa
opción, `why` sobre el borrador, `projects` o `show --diff --json`, la extensión hace lo mismo por el camino antiguo.
