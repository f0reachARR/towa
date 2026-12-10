//! Enums for the fixed strings of the API (error kinds, scopes, event kinds, ...): each
//! variant has one spelling, written once, here or next to its enum.

/// An enum whose variants are spelled as fixed strings: `as_str`, `parse`, `ALL`, `Display`
/// and serde as that string.
#[macro_export]
macro_rules! str_enum {
    (
        $(#[$m:meta])*
        $vis:vis enum $name:ident {
            $( $(#[$vm:meta])* $var:ident = $s:literal ),+ $(,)?
        }
    ) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        $vis enum $name {
            $( $(#[$vm])* $var ),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$var),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $( $name::$var => $s ),+
                }
            }

            pub fn parse(s: &str) -> Option<Self> {
                match s {
                    $( $s => Some($name::$var), )+
                    _ => None,
                }
            }

            /// Every spelling, for messages: `a, b or c`.
            pub fn choices() -> String {
                let all: Vec<&str> = Self::ALL.iter().map(|v| v.as_str()).collect();
                match all.split_last() {
                    Some((last, [])) => last.to_string(),
                    Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
                    None => String::new(),
                }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <::std::borrow::Cow<'de, str> as ::serde::Deserialize>::deserialize(d)?;
                $name::parse(&s).ok_or_else(|| {
                    ::serde::de::Error::custom(format!("{s}: not {}", $name::choices()))
                })
            }
        }

        impl From<$name> for ::serde_json::Value {
            fn from(v: $name) -> Self {
                ::serde_json::Value::String(v.as_str().to_owned())
            }
        }
    };
}

#[cfg(test)]
mod tests {
    crate::str_enum! {
        enum Color { Red = "red", DarkBlue = "dark-blue" }
    }

    #[test]
    fn spellings_go_both_ways() {
        for c in Color::ALL {
            assert_eq!(Color::parse(c.as_str()), Some(*c));
            let json = serde_json::to_string(c).unwrap();
            assert_eq!(serde_json::from_str::<Color>(&json).unwrap(), *c);
        }
        assert_eq!(Color::parse("blue"), None);
        assert_eq!(Color::choices(), "red or dark-blue");
        assert!(serde_json::from_str::<Color>("\"blue\"").is_err());
    }
}
