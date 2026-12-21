# Draws the Mirk mark (apps/studio/public/assets/logo-mark.svg) as the PNG tiles an MSIX package
# needs, at their exact sizes, so the Store and Start menu never show a blurry upscaled icon.
#
#   powershell -ExecutionPolicy Bypass -File packaging\msix\make-assets.ps1
#
# The mark is three flat shapes on a rounded square; it is redrawn here with anti-aliasing instead
# of rasterising the SVG, which keeps this script free of extra tools.

param([string]$OutDir = (Join-Path $PSScriptRoot 'Assets'))

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

function New-RoundedRect([single]$x, [single]$y, [single]$size, [single]$radius) {
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = $radius * 2
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $size - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $size - $d, $y + $size - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $size - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    return $p
}

# Shapes in the SVG's 48x48 coordinate space.
$shapes = @(
    @{ Color = '#F5F5F7'; Points = @(10, 37, 10, 12, 24, 26, 19, 31, 15.5, 27.5, 15.5, 37) },
    @{ Color = '#A1A1AA'; Points = @(24, 26, 38, 12, 38, 37, 32.5, 37, 32.5, 25, 24, 33.5) },
    @{ Color = '#F5F5F7'; Points = @(24, 10.5, 28.2, 14.7, 24, 18.9, 19.8, 14.7) }
)

# Width x height of the image, and how much of the shorter side the rounded square fills.
function Save-Mark([string]$name, [int]$width, [int]$height, [double]$fill) {
    $bmp = New-Object System.Drawing.Bitmap $width, $height, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)

    $side = [Math]::Min($width, $height) * $fill
    $scale = $side / 48.0
    $ox = ($width - $side) / 2.0
    $oy = ($height - $side) / 2.0

    $bg = New-Object System.Drawing.SolidBrush ([System.Drawing.ColorTranslator]::FromHtml('#141417'))
    $g.FillPath($bg, (New-RoundedRect $ox $oy $side (12 * $scale)))
    foreach ($s in $shapes) {
        $pts = for ($i = 0; $i -lt $s.Points.Count; $i += 2) {
            New-Object System.Drawing.PointF ([single]($ox + $s.Points[$i] * $scale)), ([single]($oy + $s.Points[$i + 1] * $scale))
        }
        $brush = New-Object System.Drawing.SolidBrush ([System.Drawing.ColorTranslator]::FromHtml($s.Color))
        $g.FillPolygon($brush, [System.Drawing.PointF[]]$pts)
    }
    $g.Dispose()
    $path = Join-Path $OutDir $name
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Host "  $name ${width}x${height}"
}

New-Item -ItemType Directory -Force $OutDir | Out-Null
Write-Host "Writing MSIX tiles to $OutDir"
Save-Mark 'Square44x44Logo.png' 44 44 1.0
Save-Mark 'Square150x150Logo.png' 150 150 0.62
Save-Mark 'Wide310x150Logo.png' 310 150 0.62
Save-Mark 'StoreLogo.png' 50 50 1.0
# Not in the package: the 1:1 logo Partner Center asks for on the Store listing page.
Save-Mark 'StoreListingLogo-300.png' 300 300 1.0
