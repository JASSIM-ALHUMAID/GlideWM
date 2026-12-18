//! Embeds the application manifest into the probe executables.
//!
//! Layered child windows are only supported for applications that declare
//! Windows 8 (or later) awareness in their manifest, so the probe carries
//! `supportedOS` entries for Windows 8, 8.1 and 10/11.

fn main() {
  let manifest = r#"
<assembly
  xmlns="urn:schemas-microsoft-com:asm.v1"
  manifestVersion="1.0"
  xmlns:asmv3="urn:schemas-microsoft-com:asm.v3"
>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 8 -->
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}" />
      <!-- Windows 8.1 -->
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}" />
      <!-- Windows 10 and 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}" />
    </application>
  </compatibility>

  <asmv3:application>
    <windowsSettings
      xmlns:ws2005="http://schemas.microsoft.com/SMI/2005/WindowsSettings"
    >
      <ws2005:dpiAware>true</ws2005:dpiAware>
    </windowsSettings>
  </asmv3:application>
</assembly>
"#;

  let mut resource = tauri_winres::WindowsResource::new();
  resource.set_manifest(manifest);
  resource.compile().expect("compile probe resources");
}
