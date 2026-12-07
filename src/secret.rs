use std::fmt;

/// Un valor que nunca debe salir en logs: llaves de los sitios, la contraseña
/// de MinIO, la cadena de conexión a Postgres. `Debug` no lo muestra y no hay
/// `Display`, así que un `{:?}` de la config no lo filtra por accidente.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// El valor en claro. Solo para usarlo (conectar, comparar), nunca para
    /// imprimirlo.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_no_muestra_el_valor() {
        let s = Secret::new("llave-super-secreta");
        assert_eq!(format!("{s:?}"), "Secret(***)");
        assert_eq!(s.expose(), "llave-super-secreta");
    }
}
