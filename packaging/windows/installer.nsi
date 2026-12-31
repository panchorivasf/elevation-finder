Unicode true
Name "Elevation Finder"
OutFile "..\..\dist\ElevationFinder_${VERSION}_x64-setup.exe"
InstallDir "$PROGRAMFILES64\Elevation Finder"
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!include "MUI2.nsh"

!define MUI_ICON "..\..\assets\icon.ico"
!define MUI_UNICON "..\..\assets\icon.ico"
!define MUI_ABORTWARNING

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Section "Install"
  SetShellVarContext all
  SetOutPath "$INSTDIR"
  File "..\..\target\release\elevation-finder.exe"
  File "..\..\assets\icon.ico"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS\Elevation Finder"
  CreateShortCut "$SMPROGRAMS\Elevation Finder\Elevation Finder.lnk" "$INSTDIR\elevation-finder.exe" "" "$INSTDIR\icon.ico"
  CreateShortCut "$SMPROGRAMS\Elevation Finder\Uninstall Elevation Finder.lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ElevationFinder" "DisplayName" "Elevation Finder"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ElevationFinder" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ElevationFinder" "DisplayIcon" "$INSTDIR\icon.ico"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ElevationFinder" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ElevationFinder" "Publisher" "Elevation Finder"
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  Delete "$INSTDIR\elevation-finder.exe"
  Delete "$INSTDIR\icon.ico"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Elevation Finder\Elevation Finder.lnk"
  Delete "$SMPROGRAMS\Elevation Finder\Uninstall Elevation Finder.lnk"
  RMDir "$SMPROGRAMS\Elevation Finder"
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ElevationFinder"
SectionEnd
