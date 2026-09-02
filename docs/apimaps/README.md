# Smithay 0.7.0 API maps

These notes were produced while designing Skarn by reading the Smithay 0.7.0
source tree (tag `v0.7.0`) and anvil/smallvil, then verified line by line by a
second pass whose findings are appended to each file under
"Critic corrections and additions". They document exactly the trait surface and
behaviour Skarn's custom Vulkan renderer and KMS backend rely on:

| File | Subject |
|------|---------|
| 01-renderer-traits.md | Renderer/Frame/Texture/Bind/Import*/ExportMem traits, geometry, elements |
| 02-gles-reference-impl.md | How GlesRenderer/PixmanRenderer implement the traits; rendering math |
| 03-drm-compositor-and-anvil-udev.md | DrmDevice/DrmCompositor/DrmOutputManager and the anvil udev flow |
| 04-vulkan-backend-allocator-dmabuf.md | Dmabuf types, fourcc<->vk::Format table, dma-buf import/export in ash |
| 05-wayland-frontend-input-desktop.md | Handler traits, delegate macros, seat/keyboard/pointer, Space/Window |
| 06-explicit-sync-scanout-details.md | Fence flow to IN_FENCE_FD, blockers, release points, scanout rules |
| 07-nvidia-kms-vulkan-research.md | External research on NVIDIA KMS/Vulkan/explicit sync |

Line numbers refer to the 0.7.0 sources. When Skarn moves to a newer Smithay,
re-verify before trusting them.
