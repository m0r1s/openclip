# Compiles convert.hlsl. It needs the Windows SDK. The build of OpenClip does not need this script.
$fxc = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\fxc.exe" | Select-Object -Last 1
foreach ($s in @(@('full', 'vs_4_0'), @('area', 'vs_4_0'), @('y_full', 'ps_4_0'), @('uv_full', 'ps_4_0'), @('y_area', 'ps_4_0'), @('uv_area', 'ps_4_0'), @('different', 'ps_4_0'))) {
    & $fxc.FullName /nologo /O3 /Qstrip_debug /Qstrip_reflect /T $s[1] /E $s[0] /Fo "$PSScriptRoot\$($s[0]).cso" "$PSScriptRoot\convert.hlsl"
}
