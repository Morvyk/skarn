//! Vulkan instance, physical device selection by DRM node, and the logical device.
//!
//! The renderer owns its own `ash::Instance`/`ash::Device` (Smithay's `backend::vulkan` helpers
//! only cover instance + physical device and cannot enable validation on demand). Physical
//! devices are matched against a [`DrmNode`] through `VK_EXT_physical_device_drm`.

use std::ffi::{c_void, CStr};
use std::fmt;
use std::sync::Arc;

use ash::{ext, khr, vk};
use smithay::backend::drm::DrmNode;

use super::VulkanError;

/// Device extensions the renderer cannot work without.
const REQUIRED_DEVICE_EXTENSIONS: &[&CStr] = &[
    ext::image_drm_format_modifier::NAME,
    ext::external_memory_dma_buf::NAME,
    khr::external_memory_fd::NAME,
    khr::external_semaphore_fd::NAME,
    khr::external_fence_fd::NAME,
    ext::queue_family_foreign::NAME,
];

/// How to pick the physical device.
#[derive(Debug, Clone, Copy)]
pub enum DeviceSelector<'a> {
    /// The device whose primary or render DRM node matches this node's major/minor.
    Node(&'a DrmNode),
    /// The first device exposing every required extension and feature.
    Any,
}

/// The Vulkan device and everything hanging off it that lives for the renderer's lifetime.
pub struct Device {
    /// The loaded Vulkan entry points; kept alive so the library stays loaded.
    pub _entry: ash::Entry,
    /// The instance.
    pub instance: ash::Instance,
    /// The selected physical device.
    pub physical: vk::PhysicalDevice,
    /// The logical device.
    pub device: ash::Device,
    /// The single graphics queue.
    pub queue: vk::Queue,
    /// The queue family index of [`Device::queue`].
    pub queue_family: u32,
    /// Physical device memory properties.
    pub memory_properties: vk::PhysicalDeviceMemoryProperties,
    /// Physical device limits.
    pub limits: vk::PhysicalDeviceLimits,
    /// `VK_KHR_external_memory_fd` entry points.
    pub ext_memory_fd: khr::external_memory_fd::Device,
    /// `VK_KHR_external_fence_fd` entry points.
    pub ext_fence_fd: khr::external_fence_fd::Device,
    /// `VK_KHR_external_semaphore_fd` entry points.
    pub ext_semaphore_fd: khr::external_semaphore_fd::Device,
    /// The render node reported through `VK_EXT_physical_device_drm`.
    pub render_node: Option<DrmNode>,
    /// The primary node reported through `VK_EXT_physical_device_drm`.
    pub primary_node: Option<DrmNode>,
    /// Human readable device name.
    pub name: String,
    /// Whether fences can be exported as `SYNC_FD`.
    pub fence_export_supported: bool,
    /// Whether `SYNC_FD` handles can be imported into binary semaphores.
    pub semaphore_import_supported: bool,
    /// Vulkan objects (images, buffers, memory, semaphores, fences, command buffers) created since
    /// the device was: a frame in steady state creates none (`VulkanRenderer::objects_created`).
    created: std::sync::atomic::AtomicU64,
    debug: Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Device")
            .field("name", &self.name)
            .field("queue_family", &self.queue_family)
            .field("render_node", &self.render_node)
            .field("primary_node", &self.primary_node)
            .finish_non_exhaustive()
    }
}

struct Candidate {
    phd: vk::PhysicalDevice,
    name: String,
    api_version: u32,
    limits: vk::PhysicalDeviceLimits,
    drm: Option<vk::PhysicalDeviceDrmPropertiesEXT<'static>>,
    missing_extensions: Vec<&'static CStr>,
    features_ok: bool,
    queue_family: Option<u32>,
}

impl Candidate {
    fn matches_node(&self, node: &DrmNode) -> bool {
        let Some(drm) = self.drm else { return false };
        let (major, minor) = (i64::from(node.major()), i64::from(node.minor()));
        (drm.has_primary == vk::TRUE && drm.primary_major == major && drm.primary_minor == minor)
            || (drm.has_render == vk::TRUE && drm.render_major == major && drm.render_minor == minor)
    }

    fn usable(&self) -> bool {
        self.missing_extensions.is_empty() && self.features_ok && self.queue_family.is_some()
    }
}

/// Forwards validation layer / driver messages to `tracing`.
unsafe extern "system" fn debug_callback(
    severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    ty: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _user_data: *mut c_void,
) -> vk::Bool32 {
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: the loader guarantees a valid callback data pointer with a NUL terminated
        // message for the duration of the call.
        let message = unsafe {
            if data.is_null() || (*data).p_message.is_null() {
                return;
            }
            CStr::from_ptr((*data).p_message).to_string_lossy().into_owned()
        };
        let ty = format!("{ty:?}").to_lowercase();
        match severity {
            vk::DebugUtilsMessageSeverityFlagsEXT::ERROR => tracing::error!(target: "skarn::vulkan", ty, "{message}"),
            vk::DebugUtilsMessageSeverityFlagsEXT::WARNING => tracing::warn!(target: "skarn::vulkan", ty, "{message}"),
            vk::DebugUtilsMessageSeverityFlagsEXT::INFO => tracing::info!(target: "skarn::vulkan", ty, "{message}"),
            _ => tracing::trace!(target: "skarn::vulkan", ty, "{message}"),
        }
    });
    vk::FALSE
}

fn drm_node_from_major_minor(major: i64, minor: i64) -> Option<DrmNode> {
    let dev = rustix::fs::makedev(u32::try_from(major).ok()?, u32::try_from(minor).ok()?);
    DrmNode::from_dev_id(dev).ok()
}

impl Device {
    /// Counts a Vulkan object created.
    pub(crate) fn note_created(&self) {
        self.created.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many objects were counted.
    pub(crate) fn created(&self) -> u64 {
        self.created.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Creates the instance, selects a physical device and creates the logical device.
    pub fn new(selector: DeviceSelector<'_>) -> Result<Arc<Device>, VulkanError> {
        // SAFETY: loading libvulkan; the entry is kept alive inside `Device`.
        let entry = unsafe { ash::Entry::load() }?;

        let want_validation = std::env::var("SKARN_VK_VALIDATION").map(|v| v == "1").unwrap_or(false);
        // SAFETY: plain enumeration calls on a loaded entry.
        let (has_validation, has_debug_utils) = unsafe {
            let layers = entry.enumerate_instance_layer_properties().unwrap_or_default();
            let has_validation = layers
                .iter()
                .any(|l| l.layer_name_as_c_str().ok() == Some(c"VK_LAYER_KHRONOS_validation"));
            let exts = entry.enumerate_instance_extension_properties(None).unwrap_or_default();
            let has_debug_utils = exts
                .iter()
                .any(|e| e.extension_name_as_c_str().ok() == Some(ext::debug_utils::NAME));
            (has_validation, has_debug_utils)
        };

        let mut layer_names = Vec::new();
        let mut extension_names = Vec::new();
        let enable_debug = want_validation && has_validation && has_debug_utils;
        if want_validation {
            if has_validation {
                tracing::info!("enabling VK_LAYER_KHRONOS_validation (SKARN_VK_VALIDATION=1)");
                layer_names.push(c"VK_LAYER_KHRONOS_validation".as_ptr());
            } else {
                tracing::warn!("SKARN_VK_VALIDATION=1 but VK_LAYER_KHRONOS_validation is not installed");
            }
            if enable_debug {
                extension_names.push(ext::debug_utils::NAME.as_ptr());
            }
        }

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"skarn")
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(c"skarn")
            .engine_version(vk::make_api_version(0, 0, 1, 0))
            .api_version(vk::API_VERSION_1_3);
        let mut debug_info = vk::DebugUtilsMessengerCreateInfoEXT::default()
            .message_severity(
                vk::DebugUtilsMessageSeverityFlagsEXT::ERROR
                    | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING
                    | vk::DebugUtilsMessageSeverityFlagsEXT::INFO,
            )
            .message_type(
                vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                    | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                    | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
            )
            .pfn_user_callback(Some(debug_callback));
        let mut instance_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_layer_names(&layer_names)
            .enabled_extension_names(&extension_names);
        if enable_debug {
            instance_info = instance_info.push_next(&mut debug_info);
        }
        // SAFETY: all pointers in `instance_info` outlive the call.
        let instance = unsafe { entry.create_instance(&instance_info, None) }?;

        let debug = if enable_debug {
            let loader = ext::debug_utils::Instance::new(&entry, &instance);
            // SAFETY: valid create info; the callback has the required signature.
            match unsafe { loader.create_debug_utils_messenger(&debug_info, None) } {
                Ok(messenger) => Some((loader, messenger)),
                Err(err) => {
                    tracing::warn!(?err, "failed to create debug messenger");
                    None
                }
            }
        } else {
            None
        };

        let result = Self::create_device(entry, instance, debug, selector);
        if let Err(err) = &result {
            tracing::error!(?err, "Vulkan device creation failed");
        }
        result
    }

    fn create_device(
        entry: ash::Entry,
        instance: ash::Instance,
        debug: Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
        selector: DeviceSelector<'_>,
    ) -> Result<Arc<Device>, VulkanError> {
        // Wrap instance + debug messenger so they are destroyed on every error path.
        struct InstanceGuard {
            instance: Option<ash::Instance>,
            debug: Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
        }
        impl Drop for InstanceGuard {
            fn drop(&mut self) {
                // SAFETY: nothing created from the instance is alive when the guard drops.
                unsafe {
                    if let Some((loader, messenger)) = self.debug.take() {
                        loader.destroy_debug_utils_messenger(messenger, None);
                    }
                    if let Some(instance) = self.instance.take() {
                        instance.destroy_instance(None);
                    }
                }
            }
        }
        let mut guard = InstanceGuard {
            instance: Some(instance),
            debug,
        };
        let instance = guard.instance.as_ref().expect("instance present");

        // SAFETY: valid instance.
        let physical_devices = unsafe { instance.enumerate_physical_devices() }?;
        let candidates: Vec<Candidate> = physical_devices
            .into_iter()
            .map(|phd| Self::inspect(instance, phd))
            .collect();

        for c in &candidates {
            tracing::debug!(
                name = %c.name,
                api = format_args!("{}.{}.{}", vk::api_version_major(c.api_version), vk::api_version_minor(c.api_version), vk::api_version_patch(c.api_version)),
                missing_extensions = ?c.missing_extensions,
                features_ok = c.features_ok,
                queue_family = ?c.queue_family,
                "Vulkan physical device"
            );
        }

        let chosen = match selector {
            DeviceSelector::Node(node) => {
                let Some(c) = candidates.iter().find(|c| c.matches_node(node)) else {
                    return Err(VulkanError::NoDeviceForNode(Some(*node)));
                };
                if !c.missing_extensions.is_empty() {
                    return Err(VulkanError::MissingExtension(
                        c.missing_extensions[0].to_str().unwrap_or("unknown extension"),
                    ));
                }
                if !c.features_ok {
                    return Err(VulkanError::Other(format!(
                        "device {} lacks timelineSemaphore/dynamicRendering/synchronization2 (Vulkan 1.3 required)",
                        c.name
                    )));
                }
                if c.queue_family.is_none() {
                    return Err(VulkanError::Other(format!("device {} has no graphics queue", c.name)));
                }
                c
            }
            DeviceSelector::Any => {
                let Some(c) = candidates.iter().find(|c| c.usable()) else {
                    if let Some(c) = candidates.iter().find(|c| !c.missing_extensions.is_empty()) {
                        return Err(VulkanError::MissingExtension(
                            c.missing_extensions[0].to_str().unwrap_or("unknown extension"),
                        ));
                    }
                    return Err(VulkanError::NoDeviceForNode(None));
                };
                c
            }
        };
        let queue_family = chosen.queue_family.expect("checked above");

        let priorities = [1.0f32];
        let queue_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&priorities)];
        let extension_ptrs: Vec<*const std::ffi::c_char> =
            REQUIRED_DEVICE_EXTENSIONS.iter().map(|e| e.as_ptr()).collect();
        let mut features12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
        let mut features13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true);
        let mut features2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut features12)
            .push_next(&mut features13);
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&extension_ptrs)
            .push_next(&mut features2);
        // SAFETY: valid physical device and create info.
        let device = unsafe { instance.create_device(chosen.phd, &device_info, None) }?;
        // SAFETY: the queue family/index were requested above.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        // SAFETY: valid physical device.
        let memory_properties = unsafe { instance.get_physical_device_memory_properties(chosen.phd) };

        let fence_export_supported = {
            let info = vk::PhysicalDeviceExternalFenceInfo::default().handle_type(vk::ExternalFenceHandleTypeFlags::SYNC_FD);
            let mut props = vk::ExternalFenceProperties::default();
            // SAFETY: valid physical device and structs.
            unsafe { instance.get_physical_device_external_fence_properties(chosen.phd, &info, &mut props) };
            props
                .external_fence_features
                .contains(vk::ExternalFenceFeatureFlags::EXPORTABLE)
        };
        let semaphore_import_supported = {
            let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let mut props = vk::ExternalSemaphoreProperties::default();
            // SAFETY: valid physical device and structs.
            unsafe { instance.get_physical_device_external_semaphore_properties(chosen.phd, &info, &mut props) };
            props
                .external_semaphore_features
                .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE)
        };
        if !fence_export_supported {
            tracing::warn!("SYNC_FD fence export unsupported: frames will be CPU-waited before scanout");
        }

        let render_node = chosen.drm.and_then(|d| {
            (d.has_render == vk::TRUE)
                .then(|| drm_node_from_major_minor(d.render_major, d.render_minor))
                .flatten()
        });
        let primary_node = chosen.drm.and_then(|d| {
            (d.has_primary == vk::TRUE)
                .then(|| drm_node_from_major_minor(d.primary_major, d.primary_minor))
                .flatten()
        });

        tracing::info!(
            name = %chosen.name,
            ?render_node,
            ?primary_node,
            queue_family,
            fence_export_supported,
            semaphore_import_supported,
            "created Vulkan device"
        );

        let instance = guard.instance.take().expect("instance present");
        let debug = guard.debug.take();
        Ok(Arc::new(Device {
            ext_memory_fd: khr::external_memory_fd::Device::new(&instance, &device),
            ext_fence_fd: khr::external_fence_fd::Device::new(&instance, &device),
            ext_semaphore_fd: khr::external_semaphore_fd::Device::new(&instance, &device),
            _entry: entry,
            instance,
            physical: chosen.phd,
            device,
            queue,
            queue_family,
            memory_properties,
            limits: chosen.limits,
            render_node,
            primary_node,
            name: chosen.name.clone(),
            fence_export_supported,
            semaphore_import_supported,
            created: std::sync::atomic::AtomicU64::new(0),
            debug,
        }))
    }

    fn inspect(instance: &ash::Instance, phd: vk::PhysicalDevice) -> Candidate {
        // SAFETY: valid physical device; every out-struct is default initialised.
        unsafe {
            let extensions = instance.enumerate_device_extension_properties(phd).unwrap_or_default();
            let has_ext = |name: &CStr| extensions.iter().any(|e| e.extension_name_as_c_str().ok() == Some(name));
            let has_drm = has_ext(ext::physical_device_drm::NAME);

            let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut props2 = vk::PhysicalDeviceProperties2::default();
            if has_drm {
                props2 = props2.push_next(&mut drm_props);
            }
            instance.get_physical_device_properties2(phd, &mut props2);
            let props = props2.properties;
            let name = props
                .device_name_as_c_str()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "unknown".to_string());

            let missing_extensions: Vec<&'static CStr> = REQUIRED_DEVICE_EXTENSIONS
                .iter()
                .copied()
                .filter(|e| !has_ext(e))
                .collect();

            let features_ok = if props.api_version >= vk::API_VERSION_1_3 {
                let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
                let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
                let mut f2 = vk::PhysicalDeviceFeatures2::default()
                    .push_next(&mut f12)
                    .push_next(&mut f13);
                instance.get_physical_device_features2(phd, &mut f2);
                f12.timeline_semaphore == vk::TRUE && f13.dynamic_rendering == vk::TRUE && f13.synchronization2 == vk::TRUE
            } else {
                false
            };

            let queue_family = instance
                .get_physical_device_queue_family_properties(phd)
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .map(|i| i as u32);

            let drm = has_drm.then(|| {
                vk::PhysicalDeviceDrmPropertiesEXT::default()
                    .has_primary(drm_props.has_primary == vk::TRUE)
                    .has_render(drm_props.has_render == vk::TRUE)
                    .primary_major(drm_props.primary_major)
                    .primary_minor(drm_props.primary_minor)
                    .render_major(drm_props.render_major)
                    .render_minor(drm_props.render_minor)
            });

            Candidate {
                phd,
                name,
                api_version: props.api_version,
                limits: props.limits,
                drm,
                missing_extensions,
                features_ok,
                queue_family,
            }
        }
    }

    /// Finds a memory type index within `type_bits` that has all of `required` flags.
    pub fn find_memory_type(&self, type_bits: u32, required: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.memory_properties.memory_type_count).find(|&i| {
            type_bits & (1 << i) != 0
                && self.memory_properties.memory_types[i as usize]
                    .property_flags
                    .contains(required)
        })
    }

    /// The memory type within `type_bits` for the first of `preferences` any type has all flags
    /// of, with that type's flags ([`preferred_memory_type`]).
    pub fn find_preferred_memory_type(
        &self,
        type_bits: u32,
        preferences: &[vk::MemoryPropertyFlags],
    ) -> Option<(u32, vk::MemoryPropertyFlags)> {
        let count = self.memory_properties.memory_type_count as usize;
        preferred_memory_type(&self.memory_properties.memory_types[..count], type_bits, preferences)
    }

    /// The DRM format modifiers the device supports for `format` (two-call enumeration).
    pub fn drm_format_modifiers(&self, format: vk::Format) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
        // SAFETY: standard two-call pattern; the vector outlives the second call.
        unsafe {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut props = vk::FormatProperties2::default().push_next(&mut list);
            self.instance
                .get_physical_device_format_properties2(self.physical, format, &mut props);
            let count = list.drm_format_modifier_count as usize;
            if count == 0 {
                return Vec::new();
            }
            let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut entries);
            let mut props = vk::FormatProperties2::default().push_next(&mut list);
            self.instance
                .get_physical_device_format_properties2(self.physical, format, &mut props);
            let written = list.drm_format_modifier_count as usize;
            entries.truncate(written.min(count));
            entries
        }
    }

    /// Checks whether a dma-buf can be imported as a 2D image with the given format, modifier
    /// and usage, returning the external memory features on success.
    pub fn query_dmabuf_image_support(
        &self,
        format: vk::Format,
        modifier: u64,
        usage: vk::ImageUsageFlags,
    ) -> Option<vk::ExternalMemoryFeatureFlags> {
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .flags(vk::ImageCreateFlags::empty())
            .push_next(&mut modifier_info)
            .push_next(&mut external_info);
        let mut external_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
        // SAFETY: valid physical device and fully initialised structs.
        let result = unsafe {
            self.instance
                .get_physical_device_image_format_properties2(self.physical, &info, &mut props)
        };
        match result {
            Ok(()) => {}
            Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED) => return None,
            Err(err) => {
                tracing::debug!(?err, ?format, modifier, "image format query failed");
                return None;
            }
        }
        let sample_counts = props.image_format_properties.sample_counts;
        let features = external_props.external_memory_properties.external_memory_features;
        if !features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE) {
            return None;
        }
        if !sample_counts.contains(vk::SampleCountFlags::TYPE_1) {
            return None;
        }
        Some(features)
    }
}

/// The union of `flags`, in a constant (`|` is not `const`).
pub const fn memory_flags(flags: &[vk::MemoryPropertyFlags]) -> vk::MemoryPropertyFlags {
    let mut raw = 0;
    let mut i = 0;
    while i < flags.len() {
        raw |= flags[i].as_raw();
        i += 1;
    }
    vk::MemoryPropertyFlags::from_raw(raw)
}

/// The index and flags of the memory type among `types` (the device's, in its order) allowed by
/// `type_bits` that has every flag of the earliest of `preferences` any of them has; the first
/// such type when several do. `None` when none has the flags of any preference.
pub fn preferred_memory_type(
    types: &[vk::MemoryType],
    type_bits: u32,
    preferences: &[vk::MemoryPropertyFlags],
) -> Option<(u32, vk::MemoryPropertyFlags)> {
    preferences.iter().find_map(|wanted| {
        types
            .iter()
            .zip(0u32..)
            .find(|(memory, index)| type_bits & (1 << index) != 0 && memory.property_flags.contains(*wanted))
            .map(|(memory, index)| (index, memory.property_flags))
    })
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: every child object is destroyed by its owner before the last `Arc<Device>`
        // is released; the renderer waits for the device to be idle in its own `Drop`.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            if let Some((loader, messenger)) = self.debug.take() {
                loader.destroy_debug_utils_messenger(messenger, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}
