; OWS Hub - hooks del instalador NSIS (hotfix 3.6.1)
;
; Al actualizar o reinstalar con el Hub abierto, el paso de copia del
; instalador fallaba con "Error opening file for writing: ows-hub.exe"
; porque el ejecutable en ejecucion bloquea su propio archivo. La
; plantilla de Tauri pide el cierre con Restart Manager, pero continua
; copiando en el acto: si el proceso (con su arbol WebView2) todavia
; esta terminando de cerrar, el archivo sigue bloqueado unos instantes.
;
; Estos hooks cierran el Hub y esperan hasta que el .exe se pueda abrir
; antes de copiar (instalacion) y antes de borrar (desinstalacion).
; La comprobacion de Restart Manager de la plantilla corre despues de
; este hook y sigue actuando como segunda red.

!macro OwsHubKillAndWait
  !define UniqueID ${__LINE__}
  Push $0
  Push $1
  StrCpy $1 0
  ows_hub_wait_${UniqueID}:
    ExecWait 'taskkill.exe /F /IM ows-hub.exe' $0
    ${If} ${FileExists} "$INSTDIR\ows-hub.exe"
      ClearErrors
      FileOpen $0 "$INSTDIR\ows-hub.exe" a
      ${IfNot} ${Errors}
        FileClose $0
        Goto ows_hub_free_${UniqueID}
      ${EndIf}
    ${Else}
      Goto ows_hub_free_${UniqueID}
    ${EndIf}
    IntOp $1 $1 + 1
    ${If} $1 >= 30
      Goto ows_hub_free_${UniqueID}
    ${EndIf}
    Sleep 500
    Goto ows_hub_wait_${UniqueID}
  ows_hub_free_${UniqueID}:
  Pop $1
  Pop $0
  !undef UniqueID
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro OwsHubKillAndWait
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro OwsHubKillAndWait
!macroend
