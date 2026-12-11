use crate::decode::{DecodeData, JsDecodeError, JsManager, RawData};

#[derive(Clone)]
pub struct DecodeManager {
    rt: JsManager,
}

impl DecodeManager {
    pub fn new(rt: JsManager) -> Self {
        Self { rt }
    }

    pub fn decode_with_code(
        &self,
        code: &str,
        data: RawData,
    ) -> Result<DecodeData, JsDecodeError> {
        let data = self.rt.eval(code, data)?;
        Ok(data)
    }
}
