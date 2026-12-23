use crate::{
	AnimatedElement, CreateInnerInfo, ValidState,
	context::Context,
	custom::{FnWrapper, Transformable},
};
use derive_setters::Setters;
use stardust_xr_asteroids_derive::Animatable;
use stardust_xr_fusion::{
	Error,
	spatial::{Spatial, SpatialRef, Transform},
	types::Vec2F,
};
use stardust_xr_molecules::{DebugSettings, UIElement, VisualDebug, button::ButtonVisualSettings};
use tracing::debug_span;

#[derive(Setters, Animatable)]
#[setters(into, strip_option)]
pub struct Button<State: ValidState> {
	transform: Transform,
	on_press: FnWrapper<dyn Fn(&mut State) + Send + Sync>,
	size: Vec2F,
	max_hover_distance: f32,
	line_thickness: f32,
	debug: Option<DebugSettings>,
}

impl<State: ValidState> std::fmt::Debug for Button<State> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Button")
			.field("transform", &self.transform)
			.field("on_press", &self.on_press)
			.field("size", &self.size)
			.field("max_hover_distance", &self.max_hover_distance)
			.field("line_thickness", &self.line_thickness)
			.field("debug", &self.debug)
			.finish()
	}
}
impl<State: ValidState> Default for Button<State> {
	fn default() -> Self {
		Button {
			transform: Transform::IDENTITY,
			on_press: FnWrapper(Box::new(|_| {})),
			size: [0.1; 2].into(),
			max_hover_distance: 0.025,
			line_thickness: 0.005,
			debug: None,
		}
	}
}
impl<State: ValidState> Button<State> {
	pub fn new(on_press: impl Fn(&mut State) + Send + Sync + 'static) -> Button<State> {
		Button {
			on_press: FnWrapper(Box::new(on_press)),
			..Default::default()
		}
	}
}
impl<State: ValidState> AnimatedElement<State> for Button<State> {
	type Inner = (Spatial, stardust_xr_molecules::button::Button, SpatialRef);
	type Error = Error;

	async fn create_inner(
		&self,
		context: &Context,
		info: CreateInnerInfo,
	) -> Result<Self::Inner, Self::Error> {
		let mut button = stardust_xr_molecules::button::Button::new(
			&context.stardust_client,
			&info.parent_space,
			self.transform,
			self.size,
			stardust_xr_molecules::button::ButtonSettings {
				max_hover_distance: self.max_hover_distance,
				visuals: Some(ButtonVisualSettings {
					line_thickness: self.line_thickness,
					accent_color: context.accent_color.color(),
				}),
			},
		)
		.await?;
		button.set_debug(self.debug);
		let root = button.touch_plane().root().spatial_ref().await?;
		info.child_space.set_parent(root.clone())?;
		info.child_space.set_transform(root, Transform::IDENTITY)?;
		Ok((info.child_space, button, info.parent_space))
	}

	fn diff(&self, old: &Self, _context: &Context, inner: &mut Self::Inner) {
		self.apply_transform(old, inner.1.touch_plane().root(), &inner.2);
		if self.size != old.size {
			inner.1.set_size(self.size);
		}
	}

	fn frame(
		&self,
		context: &Context,
		_info: &stardust_xr_fusion::client::FrameInfo,
		state: &mut State,
		inner: &mut Self::Inner,
	) {
		inner.1.settings.visuals.replace(ButtonVisualSettings {
			line_thickness: self.line_thickness,
			accent_color: context.accent_color.color(),
		});
		debug_span!("button handle events").in_scope(|| {
			inner.1.handle_events();
		});
		if inner.1.pressed() {
			(self.on_press.0)(state);
		}
	}
}
impl<State: ValidState> Transformable for Button<State> {
	fn transform(&self) -> &Transform {
		&self.transform
	}
	fn transform_mut(&mut self) -> &mut Transform {
		&mut self.transform
	}
}

#[tokio::test]
async fn asteroids_button_element() {
	use crate::{
		Reify, Tasker,
		client::{self, ClientState},
		custom::CustomElement,
		elements::Button,
	};
	use serde::{Deserialize, Serialize};

	#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
	struct TestState;
	impl crate::util::Migrate for TestState {
		type Old = Self;
	}
	impl ClientState for TestState {
		const APP_ID: &'static str = "org.asteroids.button";
	}
	impl Reify for TestState {
		fn reify(
			&self,
			_context: &Context,
			_tasks: impl Tasker<Self>,
			_props: (),
		) -> impl crate::Element<Self> {
			Button::new(|_| {
				// std::process::exit(0);
			})
			.debug(DebugSettings::default())
			.size([0.1, 0.1])
			.build()
		}
	}

	client::run::<TestState>(&[]).await.unwrap();
}
