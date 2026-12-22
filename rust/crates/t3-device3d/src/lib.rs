//! The Device panel's 3D view without a GPU 3D pipeline: T3's device models (`deviceModels.ts`,
//! `models/sources.json`), the phone it builds when it has none (`phoneScene.ts`), the orbit and
//! framing springs (`deviceMotion.ts`, `deviceFraming.ts`) and a software renderer.

pub mod glb;
pub mod math;
pub mod model;
pub mod motion;
pub mod phone;
pub mod render;
pub mod viewer;

/// `DeviceModelId`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModelId {
    IphoneDuo,
    Iphone18Pro,
    Iphone18ProMax,
    IpadPro13M5,
}

/// `resolveDeviceModelId`: only Apple devices have models.
pub fn resolve_model(platform: &str, name: &str) -> Option<ModelId> {
    if platform != "ios" {
        return None;
    }
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "iphone duo" => Some(ModelId::IphoneDuo),
        "iphone 18 pro max" => Some(ModelId::Iphone18ProMax),
        "iphone 18 pro" => Some(ModelId::Iphone18Pro),
        "ipad pro 13-inch (m5)" => Some(ModelId::IpadPro13M5),
        _ => None,
    }
}

/// The models' GLB files, shared with the web app (`apps/web/src/components/device/models`).
pub fn model_bytes(id: ModelId) -> &'static [u8] {
    match id {
        ModelId::IphoneDuo => {
            include_bytes!("../../../../apps/web/src/components/device/models/iphone-duo.glb")
        }
        ModelId::Iphone18Pro => {
            include_bytes!("../../../../apps/web/src/components/device/models/iphone-18-pro.glb")
        }
        ModelId::Iphone18ProMax => {
            include_bytes!(
                "../../../../apps/web/src/components/device/models/iphone-18-pro-max.glb"
            )
        }
        ModelId::IpadPro13M5 => {
            include_bytes!("../../../../apps/web/src/components/device/models/ipad-pro-13-m5.glb")
        }
    }
}

/// The iPad's Magic Keyboard (`deviceKeyboard`).
pub fn keyboard_bytes() -> &'static [u8] {
    include_bytes!(
        "../../../../apps/web/src/components/device/models/ipad-pro-13-m5-magic-keyboard.glb"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_model_loads_with_one_normalized_screen() {
        for id in [
            ModelId::Iphone18Pro,
            ModelId::Iphone18ProMax,
            ModelId::IpadPro13M5,
        ] {
            let model = glb::load(model_bytes(id)).expect("loads");
            let screens: Vec<_> = model
                .meshes
                .iter()
                .filter(|m| model.materials[m.material].shading == model::Shading::Screen)
                .collect();
            assert!(!screens.is_empty(), "{id:?}");
            let mut b = math::Box3::EMPTY;
            for s in &screens {
                b.union(&s.bounds);
            }
            assert!((b.size().y - 2.2).abs() < 0.001, "{id:?} {b:?}");
        }
        let keyboard = glb::load(keyboard_bytes()).expect("keyboard loads");
        assert!(!keyboard.meshes.is_empty());
    }

    #[test]
    fn names_resolve_like_the_web() {
        assert_eq!(
            resolve_model("ios", "iPhone 18 Pro"),
            Some(ModelId::Iphone18Pro)
        );
        assert_eq!(
            resolve_model("ios", "iPad Pro 13-inch (M5)"),
            Some(ModelId::IpadPro13M5)
        );
        assert_eq!(resolve_model("android", "iPhone 18 Pro"), None);
        assert_eq!(resolve_model("ios", "iPad Pro 11-inch (M5)"), None);
    }
}
