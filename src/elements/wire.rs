use crate::{
	Animatable, AnimatedElement, Context, CreateInnerInfo, FnWrapper, ValidState,
	elements::{
		PointsQueryCache, PointsQueryInner, QueryEvent, QueryableInterfaces, SampledQueryable,
	},
};
use derive_setters::Setters;
use glam::{FloatExt, Mat4, Quat, Vec3};
use gluon_ipc::{Handler, Interface, Node, RefExt};
use stardust_xr_fusion::{
	Error,
	client::FrameInfo,
	drawable::{Line, Lines, LinesExt},
	fields::{CubicBezierControlPoint, Field, FieldExt, FieldSample, Shape},
	query::{QueryableExt, QueryableId, QueryableInterface, QueryableObject},
	spatial::{Spatial, SpatialRef, Transform},
	spatial_query::{Point, PointsQuery, PointsQueryHandle, PointsQueryHandler},
	suis::InputDataType,
	types::{Color, Vec3F, rgba_linear},
};
use stardust_xr_molecules::{
	derezzable::protocol::{Derezzable as DerezzableProxy, DerezzableHandler},
	input_action::{
		InputQueue, InputSnapshot, SingleAction, grab_pinch_interact, select_pinch_interact,
	},
	lines::{LineExt, circle, line_from_points},
};
use tokio::sync::mpsc;

pub type OnChangePoints<State> = FnWrapper<dyn Fn(&mut State, Vec<WirePoint>) + Send + Sync>;
pub type ShapePath = FnWrapper<dyn Fn(&[WirePoint]) -> Vec<Vec3F> + Send + Sync>;
pub type OnConnect<State, I> = FnWrapper<dyn Fn(&mut State, FieldSample, I) + Send + Sync>;
pub type OnDisconnect<State> = FnWrapper<dyn Fn(&mut State) + Send + Sync>;

/// Where the hand was at some point while drawing a wire, in the wire's space.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WirePoint {
	pub pos: Vec3F,
	/// In seconds, only meaningful compared to the other points of the same wire.
	pub time: f32,
}

/// A cable pinched or grabbed out of its origin and dropped near a queryable to connect to it.
///
/// One field switches shape by mode: while no wire is out it's `field_shape` at the origin, to
/// grab from; once connected it's a spline along the path, to cut the wire by. Selecting it,
/// snipping it with index and middle finger, or derezzing it all cut it.
///
/// `points` is the raw stroke and stays as it was drawn. What shows up is `shape_path` of it, with
/// its end moved to the plug.
#[derive(Setters, Animatable)]
pub struct Wire<State: ValidState, I: QueryableInterfaces> {
	offset: Vec3F,
	/// The field to grab the wire out of, at the origin.
	field_shape: Shape,
	/// Color of the wire until it's connected.
	drawing_color: Color,
	connected_color: Color,
	/// Color of the ring, and the line to it, showing what the wire would connect to if let go.
	ring_color: Color,
	/// Color of the dashed line showing where the wire would be cut.
	cut_color: Color,
	thickness: f32,
	/// Radius of the spline field along a connected wire.
	wire_field_radius: f32,
	/// How far outside `field_shape` a hand or pointer can still grab.
	grab_margin: f32,
	/// How far outside a connected wire's field an input can still cut it.
	cut_margin: f32,
	/// How close the end has to be to a queryable on release to connect to it.
	snap_margin: f32,
	/// How far the connected queryable can get from the end before it counts as gone, which
	/// disconnects. Large, as the wire can't be unplugged, only cut.
	connected_margin: f32,
	#[setters(skip)]
	#[no_animate]
	shape_path: ShapePath,
	#[setters(skip)]
	points: Vec<WirePoint>,
	#[setters(skip)]
	on_change_points: OnChangePoints<State>,
	#[setters(skip)]
	on_connect: OnConnect<State, I>,
	#[setters(skip)]
	on_disconnect: OnDisconnect<State>,
}

impl<State: ValidState, I: QueryableInterfaces> std::fmt::Debug for Wire<State, I> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Wire")
			.field("offset", &self.offset)
			.field("field_shape", &self.field_shape)
			.field("drawing_color", &self.drawing_color)
			.field("connected_color", &self.connected_color)
			.field("ring_color", &self.ring_color)
			.field("cut_color", &self.cut_color)
			.field("thickness", &self.thickness)
			.field("wire_field_radius", &self.wire_field_radius)
			.field("grab_margin", &self.grab_margin)
			.field("cut_margin", &self.cut_margin)
			.field("snap_margin", &self.snap_margin)
			.field("connected_margin", &self.connected_margin)
			.field("points", &self.points)
			.finish()
	}
}
impl<State: ValidState, I: QueryableInterfaces> Wire<State, I> {
	pub fn new(
		points: Vec<WirePoint>,
		on_change_points: impl Fn(&mut State, Vec<WirePoint>) + Send + Sync + 'static,
		on_connect: impl Fn(&mut State, FieldSample, I) + Send + Sync + 'static,
		on_disconnect: impl Fn(&mut State) + Send + Sync + 'static,
	) -> Self {
		Wire {
			offset: [0.0; 3].into(),
			field_shape: Shape::Sphere { radius: 0.025 },
			drawing_color: rgba_linear!(0.0, 0.1, 1.0, 1.0),
			connected_color: rgba_linear!(0.1, 1.0, 0.1, 1.0),
			ring_color: rgba_linear!(1.0, 1.0, 1.0, 1.0),
			cut_color: rgba_linear!(1.0, 0.05, 0.05, 1.0),
			thickness: 0.002,
			wire_field_radius: 0.01,
			grab_margin: 0.01,
			cut_margin: 0.03,
			snap_margin: 0.05,
			connected_margin: 0.25,
			shape_path: FnWrapper(Box::new(|points| WireSmoothing::default().apply(points))),
			points,
			on_change_points: FnWrapper(Box::new(on_change_points)),
			on_connect: FnWrapper(Box::new(on_connect)),
			on_disconnect: FnWrapper(Box::new(on_disconnect)),
		}
	}

	/// Turns the raw stroke into the path the wire takes, [`WireSmoothing`] by default.
	///
	/// The last point is already at the plug, so end the path there to have it look plugged in.
	/// Runs again whenever the stroke, the plug or the element changes.
	pub fn shape_path(
		mut self,
		shape_path: impl Fn(&[WirePoint]) -> Vec<Vec3F> + Send + Sync + 'static,
	) -> Self {
		self.shape_path = FnWrapper(Box::new(shape_path));
		self
	}

	fn path_for(&self, inner: &WireInner<I>) -> Vec<Vec3> {
		// while drawing, our own copy of the stroke is ahead of the one in State
		let raw = match inner.mode {
			WireMode::Drawing => &inner.raw,
			WireMode::Idle | WireMode::Connected { .. } => &self.points,
		};
		let path = match inner.plug {
			// bent before shaping, so the shape holds no matter where the plug goes
			Some(plug) => (self.shape_path.0)(&bend_to(raw, plug)),
			None => (self.shape_path.0)(raw),
		};
		path.into_iter().map(Vec3::from).collect()
	}

	fn lines(&self, inner: &WireInner<I>) -> Vec<Line> {
		let color = match inner.mode {
			WireMode::Connected { .. } => self.connected_color,
			WireMode::Idle | WireMode::Drawing => self.drawing_color,
		};
		vec![
			line_from_points(inner.path.clone())
				.thickness(self.thickness)
				.color(color),
		]
	}

	fn field_shape_for(&self, inner: &WireInner<I>) -> Shape {
		match inner.mode {
			WireMode::Connected { .. } => tube_shape(&inner.path, self.wire_field_radius),
			WireMode::Idle | WireMode::Drawing => self.field_shape.clone(),
		}
	}

	/// From where the end really is, as `shape_path` can do whatever it wants with the path.
	fn query_for(&self, inner: &WireInner<I>) -> Option<(Vec3, f32)> {
		match inner.mode {
			WireMode::Idle => None,
			WireMode::Drawing => Some((inner.raw.last()?.pos.into(), self.snap_margin)),
			WireMode::Connected { .. } => Some((inner.plug?, self.connected_margin)),
		}
	}

	/// One action for both grabbing and cutting: a pinch that just cut the wire is still held
	/// afterwards, and only a new one may draw the next wire.
	fn handle_input(&self, state: &mut State, inner: &mut WireInner<I>, time: f32) {
		let connected = matches!(inner.mode, WireMode::Connected { .. });
		// not gated on order, capturing already decides who gets the input
		inner.action.update(
			false,
			&inner.input,
			|i| {
				i.distance()
					< if connected {
						self.cut_margin
					} else {
						self.grab_margin
					}
			},
			|i| {
				if connected {
					select_pinch_interact(i) || scissors_closed(i)
				} else {
					grab_pinch_interact(i)
				}
			},
		);

		let Some(actor) = inner.action.actor().cloned() else {
			if inner.action.actor_stopped() && inner.mode == WireMode::Drawing {
				self.release(state, inner);
			}
			return;
		};
		let started = inner.action.actor_started();
		if connected {
			if started {
				self.cut(state, inner);
			}
			return;
		}

		if let InputDataType::Pointer { data: p } = actor.input() {
			if started {
				// deepest_point is a distance along the ray
				inner.pointer_distance = p.deepest_point;
			} else {
				inner.pointer_distance += (actor.datamap_vec2("scroll_continuous").y * 0.01)
					+ (actor.datamap_vec2("scroll_discrete").y * 0.1);
			}
		}
		let pos = interact_point(&actor, inner.pointer_distance);
		if started {
			// grabbing the origin always draws a fresh wire out of it
			inner.mode = WireMode::Drawing;
			inner.plug = None;
			inner.raw = vec![WirePoint {
				pos: Vec3::ZERO.into(),
				time,
			}];
		}
		if inner.mode == WireMode::Drawing {
			draw_to(
				&mut inner.raw,
				WirePoint {
					pos: pos.into(),
					time,
				},
			);
			inner.path_outdated = true;
			(self.on_change_points.0)(state, inner.raw.clone());
		}
	}

	fn cut(&self, state: &mut State, inner: &mut WireInner<I>) {
		inner.mode = WireMode::Idle;
		inner.plug = None;
		(self.on_change_points.0)(state, vec![]);
		(self.on_disconnect.0)(state);
	}

	fn signifier_lines(&self, inner: &WireInner<I>) -> Vec<Line> {
		match inner.mode {
			WireMode::Idle => vec![],
			WireMode::Drawing => self.connect_signifier(inner),
			WireMode::Connected { .. } => self.cut_signifier(inner),
		}
	}

	/// A dashed line across the wire by each input that could cut it: along the fingers for
	/// scissors, otherwise diagonal.
	fn cut_signifier(&self, inner: &WireInner<I>) -> Vec<Line> {
		inner
			.input
			.input()
			.values()
			.filter_map(|input| {
				let closeness = 1.0 - (input.distance() / self.cut_margin).clamp(0.0, 1.0);
				// the lower its order, the more likely this wire is what the input gets
				let strength = closeness / (input.semantic.order + 1) as f32;
				if strength <= 0.0 {
					return None;
				}
				let fingers = scissor_fingers(input);
				let reach = match (&fingers, input.input()) {
					(Some(fingers), _) => fingers.base.midpoint(fingers.tip),
					(None, InputDataType::Pointer { data: p }) => {
						interact_point(input, p.deepest_point)
					}
					(None, _) => interact_point(input, 0.0),
				};
				let (point, tangent) = closest_on_path(&inner.path, reach)?;
				let direction = match &fingers {
					Some(fingers) => (fingers.tip - fingers.base).normalize_or(Vec3::Y),
					None => diagonal_across(tangent),
				};
				let mut color = self.cut_color;
				color.a *= strength;
				Some(
					dashes(point, direction)
						.map(move |dash| dash.thickness(self.thickness).color(color)),
				)
			})
			.flatten()
			.collect()
	}

	/// A line from the held end to where it would plug in, and a ring there that closes in as
	/// the end gets nearer.
	fn connect_signifier(&self, inner: &WireInner<I>) -> Vec<Line> {
		let (Some((_, sample)), Some(&end)) =
			(inner.closest_queryable(self.snap_margin), inner.raw.last())
		else {
			return vec![];
		};
		let end = Vec3::from(end.pos);
		const MIN_RADIUS: f32 = 0.006;
		const MAX_RADIUS: f32 = 0.02;
		// keeps the ring from being buried in the surface
		const LIFT: f32 = 0.002;

		let normal = Vec3::from(sample.gradient).normalize_or(Vec3::Y);
		let center = Vec3::from(sample.closest_point) + normal * LIFT;
		let farness = (sample.distance / self.snap_margin).clamp(0.0, 1.0);
		let radius = MIN_RADIUS + (MAX_RADIUS - MIN_RADIUS) * farness;

		// circles lie flat around Y
		let rotation = Quat::from_rotation_arc(Vec3::Y, normal);
		let mut ring = circle(32, 0.0, radius);
		for p in &mut ring.points {
			p.point = (center + rotation * Vec3::from(p.point)).into();
		}
		[ring, line_from_points(vec![end, center])]
			.into_iter()
			.map(|l| l.thickness(self.thickness).color(self.ring_color))
			.collect()
	}

	fn release(&self, state: &mut State, inner: &mut WireInner<I>) {
		let closest = inner.closest_queryable(self.snap_margin);
		// taken out of the cache to hand its interfaces over, the mode keeps its sample from here
		let Some((id, queryable)) = closest.and_then(|(id, _)| inner.cache.0.remove_entry(&id))
		else {
			// dropped on nothing, so it goes back in
			inner.mode = WireMode::Idle;
			inner.raw.clear();
			inner.path_outdated = true;
			(self.on_change_points.0)(state, vec![]);
			return;
		};

		let sample = queryable.sample;
		let mut raw = std::mem::take(&mut inner.raw);
		if let Some(end) = raw.last_mut() {
			end.pos = sample.closest_point;
		}
		inner.mode = WireMode::Connected { id, sample };
		inner.set_plug(sample.closest_point.into());
		(self.on_change_points.0)(state, raw);
		(self.on_connect.0)(state, sample, queryable.interfaces);
	}
}
impl<State: ValidState, I: QueryableInterfaces> AnimatedElement<State> for Wire<State, I> {
	type Inner = WireInner<I>;
	type Error = Error;

	async fn create_inner(
		&self,
		context: &Context,
		info: CreateInnerInfo,
	) -> Result<Self::Inner, Self::Error> {
		if self.offset != [0.0; 3].into() {
			let _ = info.child_space.set_relative_transform(
				info.parent_space.clone(),
				Transform::from_translation(self.offset),
			);
		}

		// a fresh element doesn't know what it was connected to, so it starts idle
		let mode = WireMode::Idle;
		let field_shape = self.field_shape.clone();
		let (field, _field_ref) = Field::new(
			&context.stardust_client,
			&info.child_space,
			field_shape.clone(),
		)
		.await?;
		let input = InputQueue::new(
			&context.stardust_client,
			info.child_space.clone(),
			field.clone(),
			info.child_space.spatial_ref().await?,
		)
		.await?;

		// filled in by the first frame
		let lines = Lines::new(&context.stardust_client, &info.child_space, vec![]).await?;
		let signifier = Lines::new(&context.stardust_client, &info.child_space, vec![]).await?;

		let (tx, events) = mpsc::unbounded_channel();
		let (query_node, query_handler) = PointsQueryHandler::new_node(PointsQueryInner { tx })?;
		// samples come back in child_space, the same space the path lives in
		let query = context
			.stardust_client
			.spatial_query_interface()
			.points_query(PointsQuery {
				handler: query_handler.into(),
				interfaces: I::interface_dependencies(),
				reference_spatial: info.child_space.spatial_ref().await?,
				points: vec![],
			})
			.await??;

		let (derez_tx, derezzed) = mpsc::unbounded_channel();
		let (derez_node, derezzable) = DerezzableProxy::new_node(WireDerez(derez_tx))?;
		let queryable = QueryableObject::new(
			&context.stardust_client,
			info.child_space.clone(),
			field.clone(),
		)
		.await?;
		let queryable_id = queryable.id().await?;
		let derez_interface = queryable
			.add_interface(&derezzable, DerezzableProxy::ID)
			.await??;

		Ok(WireInner {
			parent: info.parent_space,
			root: info.child_space,
			field,
			field_shape,
			input,
			action: SingleAction::default(),
			pointer_distance: 0.0,
			lines,
			wire_lines: vec![],
			signifier,
			signifier_lines: vec![],
			_query_node: query_node,
			query,
			queried: None,
			events,
			cache: PointsQueryCache::default(),
			mode,
			raw: Vec::new(),
			plug: None,
			path: Vec::new(),
			path_outdated: true,
			derezzed,
			queryable_id,
			_derez_interface: derez_interface,
			_queryable: queryable,
			_derez_node: derez_node,
		})
	}
	fn diff(&self, old_self: &Self, _context: &Context, inner: &mut Self::Inner) {
		if self.offset != old_self.offset {
			let _ = inner.root.set_relative_transform(
				inner.parent.clone(),
				Transform::from_translation(self.offset),
			);
		}
		// closures can't be compared, so any new element could shape the path differently
		inner.path_outdated = true;
	}
	fn frame(
		&self,
		context: &Context,
		_info: &FrameInfo,
		state: &mut State,
		inner: &mut Self::Inner,
	) {
		inner.handle_query_events(state, &self.on_disconnect);
		let mut derezzed = false;
		while inner.derezzed.try_recv().is_ok() {
			derezzed = true;
		}
		// only a connected wire has anything to cut
		if derezzed && matches!(inner.mode, WireMode::Connected { .. }) {
			self.cut(state, inner);
		}
		if let Some(anchor) = inner.anchor() {
			inner.set_plug(anchor.closest_point.into());
		}
		if inner.input.handle_events() {
			self.handle_input(state, inner, context.time());
		}
		// mode changes happen here rather than in diff, so the field and query follow up here
		if inner.path_outdated {
			inner.path = self.path_for(inner);
			inner.path_outdated = false;
		}
		inner.set_field_shape(self.field_shape_for(inner));
		inner.set_query(self.query_for(inner));
		inner.set_wire_lines(self.lines(inner));
		inner.set_signifier(self.signifier_lines(inner));
	}
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WireMode {
	/// No wire out, the origin can be grabbed.
	Idle,
	/// The end is held and being drawn out.
	Drawing,
	/// Plugged into a queryable, with its latest sample in the wire's space.
	Connected {
		id: QueryableId,
		sample: FieldSample,
	},
}

pub struct WireInner<I: QueryableInterfaces> {
	parent: SpatialRef,
	root: Spatial,
	field: Field,
	field_shape: Shape,
	input: InputQueue,
	action: SingleAction,
	pointer_distance: f32,
	lines: Lines,
	wire_lines: Vec<Line>,
	signifier: Lines,
	signifier_lines: Vec<Line>,
	_query_node: Node<PointsQueryInner>,
	query: PointsQueryHandle,
	/// What the query was last set to, so it's only updated on a real change.
	queried: Option<(Vec3, f32)>,
	events: mpsc::UnboundedReceiver<QueryEvent<FieldSample>>,
	cache: PointsQueryCache<I>,
	mode: WireMode,
	/// The stroke as it's being drawn, as State only catches up next frame.
	raw: Vec<WirePoint>,
	/// Where the end is or last was plugged in. Outlives the connection so a wire whose target is
	/// gone stays where it was.
	plug: Option<Vec3>,
	/// The shaped path, what's drawn and cut.
	path: Vec<Vec3>,
	path_outdated: bool,
	derezzed: mpsc::UnboundedReceiver<()>,
	/// Our own queryable, so a wire looking for derezzables doesn't plug into itself.
	queryable_id: QueryableId,
	_derez_interface: QueryableInterface,
	_queryable: QueryableObject,
	_derez_node: Node<WireDerez>,
}

#[derive(Handler)]
struct WireDerez(mpsc::UnboundedSender<()>);
impl DerezzableHandler for WireDerez {
	async fn derez(&self, _ctx: gluon_ipc::Context) {
		let _ = self.0.send(());
	}
}

impl<I: QueryableInterfaces> WireInner<I> {
	/// Where the connected queryable's surface is, in the wire's space, for the path to follow.
	pub fn anchor(&self) -> Option<FieldSample> {
		match self.mode {
			WireMode::Connected { sample, .. } => Some(sample),
			_ => None,
		}
	}

	fn set_plug(&mut self, plug: Vec3) {
		if self.plug != Some(plug) {
			self.plug = Some(plug);
			self.path_outdated = true;
		}
	}

	/// What letting go would connect to, shared by the signifier and the release so they agree.
	fn closest_queryable(&self, snap_margin: f32) -> Option<(QueryableId, FieldSample)> {
		self.cache
			.0
			.iter()
			.map(|(id, q)| (*id, q.sample))
			.filter(|(_, sample)| sample.distance <= snap_margin)
			.min_by(|(_, a), (_, b)| a.distance.total_cmp(&b.distance))
	}

	fn set_wire_lines(&mut self, lines: Vec<Line>) {
		if lines != self.wire_lines {
			let _ = self.lines.set_lines(lines.clone());
			self.wire_lines = lines;
		}
	}

	fn set_signifier(&mut self, lines: Vec<Line>) {
		if lines != self.signifier_lines {
			let _ = self.signifier.set_lines(lines.clone());
			self.signifier_lines = lines;
		}
	}

	fn set_field_shape(&mut self, shape: Shape) {
		if shape != self.field_shape {
			let _ = self.field.set_shape(shape.clone());
			self.field_shape = shape;
		}
	}

	fn set_query(&mut self, query: Option<(Vec3, f32)>) {
		// moving the query moves the closest point, which moves the end: a dead zone stops that
		// feeding back on itself forever
		const MIN_MOVE: f32 = 0.0005;
		let changed = match (self.queried, query) {
			(Some((old_pos, old_margin)), Some((pos, margin))) => {
				old_margin != margin || old_pos.distance(pos) > MIN_MOVE
			}
			(None, None) => false,
			_ => true,
		};
		if !changed {
			return;
		}
		self.queried = query;
		let points = query
			.map(|(pos, margin)| {
				vec![Point {
					point: pos.into(),
					margin,
				}]
			})
			.unwrap_or_default();
		let _ = self.query.update(points);
	}

	fn handle_query_events<State: ValidState>(
		&mut self,
		state: &mut State,
		on_disconnect: &OnDisconnect<State>,
	) {
		while let Ok(event) = self.events.try_recv() {
			match event {
				QueryEvent::Entered(id, field, spatial, interfaces, sample) => {
					if id == self.queryable_id {
						continue;
					}
					let Some(interfaces) = I::from_queried(&interfaces) else {
						continue;
					};
					self.cache.0.insert(
						id,
						SampledQueryable {
							spatial,
							field,
							interfaces,
							sample,
						},
					);
				}
				QueryEvent::InterfacesChanged(id, interfaces) => {
					match I::from_queried(&interfaces) {
						Some(interfaces) => {
							if let Some(q) = self.cache.0.get_mut(&id) {
								q.interfaces = interfaces;
							}
						}
						// no longer satisfies I, so it's as good as gone
						None => self.lost(id, state, on_disconnect),
					}
				}
				QueryEvent::Moved(id, new_sample) => {
					if let WireMode::Connected {
						id: connected,
						sample,
					} = &mut self.mode && *connected == id
					{
						*sample = new_sample;
					} else if let Some(q) = self.cache.0.get_mut(&id) {
						q.sample = new_sample;
					}
				}
				QueryEvent::Left(id) => self.lost(id, state, on_disconnect),
			}
		}
	}

	fn lost<State: ValidState>(
		&mut self,
		id: QueryableId,
		state: &mut State,
		on_disconnect: &OnDisconnect<State>,
	) {
		self.cache.0.remove(&id);
		if matches!(self.mode, WireMode::Connected { id: connected, .. } if connected == id) {
			self.mode = WireMode::Idle;
			(on_disconnect.0)(state);
		}
	}
}

fn interact_point(input: &InputSnapshot, pointer_distance: f32) -> Vec3 {
	match input.input() {
		InputDataType::Hand { data: hand } => Vec3::from(hand.thumb.tip.pose.position)
			.lerp(Vec3::from(hand.index.tip.pose.position), 0.5),
		InputDataType::Tip { data: tip } => Vec3::from(tip.pose.position),
		InputDataType::Pointer { data: pointer } => {
			Vec3::from(pointer.pose.position)
				+ Vec3::from(pointer.direction()).normalize() * pointer_distance
		}
	}
}

/// The line down the middle of a hand's index and middle finger.
struct ScissorFingers {
	base: Vec3,
	tip: Vec3,
	angle: f32,
}

/// `None` unless it's a hand with index and middle out and the other two folded away.
fn scissor_fingers(input: &InputSnapshot) -> Option<ScissorFingers> {
	const MAX_EXTENDED_CURL: f32 = 0.35;
	const MIN_FOLDED_CURL: f32 = 0.4;

	let InputDataType::Hand { data: hand } = input.input() else {
		return None;
	};
	let extended = [&hand.index, &hand.middle]
		.into_iter()
		.all(|f| hand.finger_curl(f) < MAX_EXTENDED_CURL);
	let folded = [&hand.ring, &hand.little]
		.into_iter()
		.all(|f| hand.finger_curl(f) > MIN_FOLDED_CURL);
	if !extended || !folded {
		return None;
	}
	let [index_base, index_tip, middle_base, middle_tip] = [
		&hand.index.proximal,
		&hand.index.tip,
		&hand.middle.proximal,
		&hand.middle.tip,
	]
	.map(|joint| Vec3::from(joint.pose.position));
	Some(ScissorFingers {
		base: index_base.midpoint(middle_base),
		tip: index_tip.midpoint(middle_tip),
		angle: (index_tip - index_base).angle_between(middle_tip - middle_base),
	})
}

/// Scissors only have to be shut: the action needs an input to hover before it triggers, so
/// they have to close by the wire, not arrive closed.
fn scissors_closed(input: &InputSnapshot) -> bool {
	const CLOSED_ANGLE: f32 = 8.0_f32.to_radians();
	scissor_fingers(input).is_some_and(|fingers| fingers.angle < CLOSED_ANGLE)
}

fn closest_on_segment(start: Vec3, end: Vec3, to: Vec3) -> Vec3 {
	let along = end - start;
	let t = (to - start).dot(along) / along.length_squared().max(f32::EPSILON);
	start + along * t.clamp(0.0, 1.0)
}

/// The point on the path closest to `to`, and the path's direction there.
fn closest_on_path(path: &[Vec3], to: Vec3) -> Option<(Vec3, Vec3)> {
	path.windows(2)
		.map(|w| {
			(
				closest_on_segment(w[0], w[1], to),
				(w[1] - w[0]).normalize_or(Vec3::X),
			)
		})
		.min_by(|(a, _), (b, _)| a.distance_squared(to).total_cmp(&b.distance_squared(to)))
}

/// 45 degrees across the wire, leaning towards local up.
fn diagonal_across(tangent: Vec3) -> Vec3 {
	// a wire running straight up has no up side, so it leans sideways instead
	let up = if tangent.y.abs() > 0.99 {
		Vec3::X
	} else {
		Vec3::Y
	};
	let across = up.reject_from_normalized(tangent).normalize_or(Vec3::X);
	(tangent + across).normalize_or(Vec3::Y)
}

/// A dashed line through `center`, with the middle dash on it.
fn dashes(center: Vec3, direction: Vec3) -> impl Iterator<Item = Line> {
	const SIDE_DASHES: i32 = 2;
	const DASH: f32 = 0.006;
	const GAP: f32 = 0.005;
	(-SIDE_DASHES..=SIDE_DASHES).map(move |i| {
		let middle = center + direction * (i as f32 * (DASH + GAP));
		let half = direction * (DASH * 0.5);
		line_from_points(vec![middle - half, middle + half])
	})
}

/// Moves the tip of the stroke, only leaving a sample behind once it's actually gone somewhere so
/// a hand held still doesn't pile them up.
fn draw_to(raw: &mut Vec<WirePoint>, tip: WirePoint) {
	const MIN_MOVE: f32 = 0.002;
	match raw.as_mut_slice() {
		[.., kept, last] if Vec3::from(kept.pos).distance(tip.pos.into()) < MIN_MOVE => *last = tip,
		_ => raw.push(tip),
	}
}

/// Comet's stroke smoothing, the default for [`Wire::shape_path`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WireSmoothing {
	/// Distance between points along the path.
	pub point_spacing: f32,
	/// How many times smoothing goes over the path, more irons out longer bends.
	pub sweeps: u32,
	/// Drawing speed in m/s that gets smoothed fully, slower drawing keeps its detail.
	pub reference_speed: f32,
}
impl Default for WireSmoothing {
	fn default() -> Self {
		WireSmoothing {
			point_spacing: 0.004,
			sweeps: 60,
			reference_speed: 0.3,
		}
	}
}
impl WireSmoothing {
	pub fn apply(&self, raw: &[WirePoint]) -> Vec<Vec3F> {
		let (mut points, times): (Vec<Vec3>, Vec<f32>) =
			resample(raw, self.point_spacing).into_iter().unzip();
		// weights come from the unsmoothed points so relaxing can't feed back into them
		let weights: Vec<(f32, f32)> = points
			.windows(3)
			.zip(times.windows(3))
			.map(|(p, time)| {
				let before = p[0].distance(p[1]);
				let total = before + p[1].distance(p[2]);
				let t = if total > 0.0 { before / total } else { 0.5 };
				let elapsed = time[2] - time[0];
				let pull = if elapsed > 0.0 {
					(total / elapsed / self.reference_speed.max(f32::EPSILON)).min(1.0)
				} else {
					1.0
				};
				(t, pull)
			})
			.collect();
		for _ in 0..self.sweeps {
			for (i, &(t, pull)) in weights.iter().enumerate() {
				let target = points[i].lerp(points[i + 2], t);
				points[i + 1] = points[i + 1].lerp(target, pull);
			}
		}
		points.into_iter().map(Into::into).collect()
	}
}

/// Even arc length spacing, so smoothing pulls the same amount no matter how fast it's drawn.
fn resample(raw: &[WirePoint], spacing: f32) -> Vec<(Vec3, f32)> {
	let (Some(first), Some(tip)) = (raw.first(), raw.last()) else {
		return Vec::new();
	};
	// a spacing of 0 would never get anywhere
	let spacing = spacing.max(0.001);
	let mut out = vec![(Vec3::from(first.pos), first.time)];
	let mut residual = 0.0;
	for w in raw.windows(2) {
		let (a, b) = (Vec3::from(w[0].pos), Vec3::from(w[1].pos));
		let segment = a.distance(b);
		if segment < 1e-5 {
			continue;
		}
		let mut along = spacing - residual;
		while along <= segment {
			let t = along / segment;
			out.push((a.lerp(b, t), w[0].time.lerp(w[1].time, t)));
			along += spacing;
		}
		residual = segment - (along - spacing);
	}
	let tip = (Vec3::from(tip.pos), tip.time);
	if out[out.len() - 1].0.distance(tip.0) > 1e-5 {
		out.push(tip);
	}
	out
}

/// Moves the stroke's end to `end`, spreading that out along it so the start stays where it is.
/// Times stretch along with it, so each part still counts as drawn at the speed it was.
fn bend_to(raw: &[WirePoint], end: Vec3) -> Vec<WirePoint> {
	let (Some(&first), Some(last)) = (raw.first(), raw.last()) else {
		return Vec::new();
	};
	let moved = end - Vec3::from(last.pos);
	let length = |w: &[WirePoint]| Vec3::from(w[0].pos).distance(w[1].pos.into());
	let total: f32 = raw.windows(2).map(length).sum();
	if total <= f32::EPSILON {
		return vec![
			first,
			WirePoint {
				pos: end.into(),
				time: last.time,
			},
		];
	}
	let mut bent = vec![first];
	let mut along = 0.0;
	for w in raw.windows(2) {
		let segment = length(w);
		along += segment;
		let prev = bent[bent.len() - 1];
		let pos = Vec3::from(w[1].pos) + moved * (along / total);
		let stretch = if segment > 1e-5 {
			pos.distance(prev.pos.into()) / segment
		} else {
			1.0
		};
		bent.push(WirePoint {
			pos: pos.into(),
			time: prev.time + (w[1].time - w[0].time) * stretch,
		});
	}
	bent
}

/// The fewest of the path's points that stay within `tolerance` of it (Ramer-Douglas-Peucker).
fn simplify(path: &[Vec3], tolerance: f32) -> Vec<Vec3> {
	if path.len() < 3 {
		return path.to_vec();
	}
	let mut keep = vec![false; path.len()];
	keep[0] = true;
	keep[path.len() - 1] = true;
	let mut spans = vec![(0, path.len() - 1)];
	while let Some((start, end)) = spans.pop() {
		let furthest = (start + 1..end)
			.map(|i| {
				let on_span = closest_on_segment(path[start], path[end], path[i]);
				(i, on_span.distance(path[i]))
			})
			.max_by(|(_, a), (_, b)| a.total_cmp(b));
		if let Some((i, distance)) = furthest
			&& distance > tolerance
		{
			keep[i] = true;
			spans.extend([(start, i), (i, end)]);
		}
	}
	path.iter()
		.zip(keep)
		.filter_map(|(&point, keep)| keep.then_some(point))
		.collect()
}

/// A tube along the path. Its segments are straight and as few as the shape allows, as corners have
/// to stay corners and sampling the field costs more with each point.
fn tube_shape(path: &[Vec3], radius: f32) -> Shape {
	let points = simplify(path, radius * 0.25);
	match points.as_slice() {
		[] => Shape::Sphere { radius },
		[only] => Shape::Transform {
			shape: Box::new(Shape::Sphere { radius }),
			transform: Mat4::from_translation(*only).into(),
		},
		_ => {
			let last = points.len() - 1;
			Shape::CubicBezierSpline {
				points: (0..=last)
					.map(|i| {
						let anchor = points[i];
						let towards = |other: Vec3| anchor.lerp(other, 1.0 / 3.0).into();
						CubicBezierControlPoint {
							handle_in: towards(points[i.saturating_sub(1)]),
							anchor: anchor.into(),
							handle_out: towards(points[(i + 1).min(last)]),
							thickness: radius,
						}
					})
					.collect(),
				cyclic: false,
			}
		}
	}
}

#[cfg(test)]
fn wire_point(pos: Vec3, time: f32) -> WirePoint {
	WirePoint {
		pos: pos.into(),
		time,
	}
}

#[cfg(test)]
/// 5mm to either side along 20cm, drawn over `duration` seconds
fn zigzag(duration: f32) -> Vec<WirePoint> {
	(0..=40)
		.map(|i| {
			let pos = Vec3::new(i as f32 * 0.005, [0.0, 0.005, 0.0, -0.005][i % 4], 0.0);
			wire_point(pos, i as f32 / 40.0 * duration)
		})
		.collect()
}

#[test]
fn smoothing_follows_speed_and_keeps_ends() {
	let wobble = |path: &[Vec3F]| path.iter().map(|p| p.y.abs()).fold(0.0, f32::max);
	let fast = WireSmoothing::default().apply(&zigzag(0.3));
	let slow = WireSmoothing::default().apply(&zigzag(60.0));
	assert!(wobble(&fast) < 0.001, "{}", wobble(&fast));
	assert!(wobble(&slow) > wobble(&fast) * 2.0, "{}", wobble(&slow));
	assert_eq!(Vec3::from(fast[0]), Vec3::ZERO);
	assert!(Vec3::from(fast[fast.len() - 1]).distance(Vec3::X * 0.2) < 1e-4);
	assert!(WireSmoothing::default().apply(&[]).is_empty());
}

#[test]
fn holding_still_keeps_stroke_small() {
	let mut raw = vec![wire_point(Vec3::ZERO, 0.0)];
	for i in 0..1000 {
		let pos = Vec3::X * 0.1 + Vec3::Y * if i % 2 == 0 { 0.0005 } else { 0.0 };
		draw_to(&mut raw, wire_point(pos, i as f32 / 90.0));
	}
	assert!(raw.len() <= 3, "{}", raw.len());
}

#[test]
fn bending_keeps_start_and_drawing_speed() {
	let raw = zigzag(2.0);
	let end = Vec3::new(0.2, 0.0, 0.6);
	let bent = bend_to(&raw, end);
	assert_eq!(bent[0], raw[0]);
	assert!(Vec3::from(bent[40].pos).distance(end) < 1e-5);

	let speed =
		|w: &[WirePoint]| Vec3::from(w[0].pos).distance(w[1].pos.into()) / (w[1].time - w[0].time);
	for (old, new) in raw.windows(2).zip(bent.windows(2)) {
		assert!((speed(old) / speed(new) - 1.0).abs() < 0.01);
	}

	// a stroke that went nowhere still reaches the plug
	let nowhere = [wire_point(Vec3::ZERO, 0.0); 2];
	assert_eq!(Vec3::from(bend_to(&nowhere, end)[1].pos), end);
	assert!(bend_to(&[], end).is_empty());
}

#[test]
fn field_keeps_corners_and_drops_the_rest() {
	// a circuit trace: along, 45 degrees up, along
	let corners = [
		Vec3::ZERO,
		Vec3::X * 0.1,
		Vec3::new(0.15, 0.05, 0.0),
		Vec3::new(0.3, 0.05, 0.0),
	];
	let dense: Vec<Vec3> = corners
		.windows(2)
		.flat_map(|w| (0..20).map(|i| w[0].lerp(w[1], i as f32 / 20.0)))
		.chain([corners[3]])
		.collect();
	assert_eq!(simplify(&dense, 0.001), corners);
	assert_eq!(simplify(&corners, 0.001), corners);
}

#[test]
fn cut_lands_where_input_crosses() {
	let path = [Vec3::ZERO, Vec3::X * 0.1, Vec3::X * 0.2];

	let (point, tangent) = closest_on_path(&path, Vec3::new(0.15, 0.03, 0.0)).unwrap();
	assert!(point.distance(Vec3::X * 0.15) < 1e-5);
	assert_eq!(tangent, Vec3::X);
	// past the end stays on the end
	let (point, _) = closest_on_path(&path, Vec3::X).unwrap();
	assert!(point.distance(Vec3::X * 0.2) < 1e-5);
	assert!(closest_on_path(&[], Vec3::ZERO).is_none());

	// always at 45 degrees to the wire, even when it runs straight up
	for tangent in [Vec3::X, Vec3::NEG_Z, Vec3::Y, Vec3::ONE.normalize()] {
		let angle = diagonal_across(tangent).angle_between(tangent);
		assert!((angle.to_degrees() - 45.0).abs() < 0.1, "{tangent}");
	}
}

/// Only runs along an axis or at 45 degrees between two, like a trace on a circuit board.
#[cfg(test)]
fn circuit_trace(raw: &[WirePoint]) -> Vec<Vec3F> {
	const GRID: f32 = 0.02;
	let smooth: Vec<Vec3> = WireSmoothing::default()
		.apply(raw)
		.into_iter()
		.map(Vec3::from)
		.collect();
	let mut corners = simplify(&smooth, GRID);
	// on a grid so a wobbly hand doesn't turn into tiny steps, besides the ends
	let last = corners.len().saturating_sub(1);
	for corner in corners.iter_mut().take(last).skip(1) {
		*corner = (*corner / GRID).round() * GRID;
	}

	let mut path: Vec<Vec3> = corners.first().copied().into_iter().collect();
	for w in corners.windows(2) {
		let delta = w[1] - w[0];
		let mut axes = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| axis * delta.dot(axis));
		axes.sort_by(|a, b| b.length().total_cmp(&a.length()));
		let [long, mid, short] = axes;
		let direction = long.normalize_or_zero();
		// both diagonals cover as much of the long axis as of their own
		let after_mid = long.length() - mid.length();
		let short_diagonal = short.clamp_length_max(after_mid);
		let straight = direction * (after_mid - short_diagonal.length());

		let mut at = w[0];
		for leg in [
			straight * 0.5,
			direction * mid.length() + mid,
			direction * short_diagonal.length() + short_diagonal,
			short - short_diagonal,
			straight * 0.5,
		] {
			if leg.length() > 1e-5 {
				at += leg;
				path.push(at);
			}
		}
	}
	path.into_iter().map(Into::into).collect()
}

/// Coils around the smoothed path like a phone cord, closing in at both ends to meet it.
#[cfg(test)]
fn spiral(raw: &[WirePoint]) -> Vec<Vec3F> {
	const RADIUS: f32 = 0.008;
	const TURN_LENGTH: f32 = 0.02;
	const TAPER: f32 = 0.03;
	const SUBDIVISIONS: usize = 4;

	let smooth: Vec<Vec3> = WireSmoothing::default()
		.apply(raw)
		.into_iter()
		.map(Vec3::from)
		.collect();
	let (Some(&first), Some(&last)) = (smooth.first(), smooth.last()) else {
		return vec![];
	};
	let total: f32 = smooth.windows(2).map(|w| w[0].distance(w[1])).sum();

	let mut path = vec![first];
	let mut along = 0.0;
	let mut tangent = Vec3::X;
	let mut side = Vec3::Y;
	for w in smooth.windows(2) {
		let segment = w[0].distance(w[1]);
		// turned along with the path rather than worked out fresh, or coils would flip over
		let next = (w[1] - w[0]).normalize_or(tangent);
		side = Quat::from_rotation_arc(tangent, next) * side;
		side = side
			.reject_from(next)
			.normalize_or(next.any_orthonormal_vector());
		tangent = next;
		for i in 1..=SUBDIVISIONS {
			let t = i as f32 / SUBDIVISIONS as f32;
			let here = along + segment * t;
			let radius = RADIUS * (here.min(total - here) / TAPER).clamp(0.0, 1.0);
			let turn = Quat::from_axis_angle(tangent, here / TURN_LENGTH * std::f32::consts::TAU);
			path.push(w[0].lerp(w[1], t) + turn * side * radius);
		}
		along += segment;
	}
	if let Some(end) = path.last_mut() {
		*end = last;
	}
	path.into_iter().map(Into::into).collect()
}

#[test]
fn custom_shapes_reach_the_plug() {
	let curve: Vec<WirePoint> = (0..=60)
		.map(|i| {
			let t = i as f32 / 60.0;
			wire_point(Vec3::new(t * 0.4, (t * 5.0).sin() * 0.08, t * t * 0.1), t)
		})
		.collect();
	let plug = Vec3::new(0.35, -0.12, 0.2);
	let bent = bend_to(&curve, plug);
	for shape in [circuit_trace, spiral] {
		let path: Vec<Vec3> = shape(&bent).into_iter().map(Vec3::from).collect();
		assert!(path.len() > 3);
		assert_eq!(path[0], Vec3::ZERO);
		assert!(path[path.len() - 1].distance(plug) < 1e-4);
		assert!(path.iter().all(|p| p.is_finite()));
		assert!(shape(&[]).is_empty());
		assert!(shape(&bent[..1]).len() == 1);
	}

	let trace = circuit_trace(&bent);
	for w in trace.windows(2) {
		let leg = (Vec3::from(w[1]) - Vec3::from(w[0])).abs();
		let mut sizes = leg.to_array();
		sizes.sort_by(f32::total_cmp);
		let [short, mid, long] = sizes;
		assert!(short < 1e-5, "{leg}");
		assert!(mid < 1e-5 || (long - mid).abs() < 1e-5, "{leg}");
	}
}

/// Manual test: three wires above each other, smooth, circuit trace and spiral. Pinch a sphere and
/// drag a wire onto a box to connect, grab the box around. Cut the wire by pinching it, snipping it
/// with index and middle finger, or derezzing it.
#[tokio::test]
async fn asteroids_wire_element() {
	use crate::{
		Context, Entity, Tasker,
		client::{self, ClientState},
		components::{Derezzable, Grabbable},
		custom::{CustomElement, Transformable},
		elements::{Lines, Spatial},
	};
	use serde::{Deserialize, Serialize};
	use stardust_xr_fusion::types::Posef;
	use stardust_xr_molecules::{
		derezzable::protocol::Derezzable as DerezzableProxy,
		lines::{LineExt, shape},
	};

	const HEIGHTS: [f32; 3] = [0.15, 0.0, -0.15];

	#[derive(Serialize, Deserialize)]
	struct Row {
		target: Posef,
		#[serde(skip)]
		points: Vec<WirePoint>,
		#[serde(skip)]
		derezzable: Option<DerezzableProxy>,
	}
	#[derive(Serialize, Deserialize)]
	#[serde(default)]
	struct TestState {
		rows: [Row; 3],
	}
	impl Default for TestState {
		fn default() -> Self {
			TestState {
				rows: HEIGHTS.map(|y| Row {
					target: Posef {
						position: [0.2, y, -0.5].into(),
						..Default::default()
					},
					points: Vec::new(),
					derezzable: None,
				}),
			}
		}
	}
	impl crate::util::Migrate for TestState {
		type Old = Self;
	}
	impl ClientState for TestState {
		const APP_ID: &'static str = "org.asteroids.wire";
	}
	impl crate::Reify for TestState {
		fn reify(
			&self,
			_context: &Context,
			_tasks: impl Tasker<Self>,
			_props: (),
		) -> impl crate::Element<Self> {
			type ShapeFn = fn(&[WirePoint]) -> Vec<Vec3F>;
			let looks: [(ShapeFn, Color); 3] = [
				(
					|points| WireSmoothing::default().apply(points),
					rgba_linear!(0.0, 0.4, 1.0, 1.0),
				),
				(circuit_trace, rgba_linear!(0.1, 1.0, 0.1, 1.0)),
				(spiral, rgba_linear!(1.0, 0.3, 0.0, 1.0)),
			];

			Spatial::default()
				.build()
				.children(
					looks
						.into_iter()
						.enumerate()
						.map(|(i, (shape_path, color))| {
							let origin = Vec3::new(-0.2, HEIGHTS[i], -0.5);
							let origin_shape = Shape::Sphere { radius: 0.025 };
							let target = Shape::Box {
								size: [0.05; 3].into(),
							};
							let mut drawing_color = color;
							drawing_color.a = 0.4;

							Spatial::default()
								.build()
								.child(
									Wire::<Self, (DerezzableProxy,)>::new(
										self.rows[i].points.clone(),
										move |s, points| s.rows[i].points = points,
										move |s, _sample, interfaces| {
											s.rows[i].derezzable.replace(interfaces.0);
										},
										move |s| {
											s.rows[i].derezzable.take();
										},
									)
									.offset(origin.into())
									.field_shape(origin_shape.clone())
									.shape_path(shape_path)
									.drawing_color(drawing_color)
									.connected_color(color)
									.thickness(0.004)
									.build(),
								)
								.child(
									Lines::new(
										shape(Shape::Transform {
											shape: Box::new(origin_shape),
											transform: Mat4::from_translation(origin).into(),
										})
										.into_iter()
										.map(|l| l.color(color).thickness(0.003)),
									)
									.build(),
								)
								.child(
									Entity::new(target.clone())
										.pose(self.rows[i].target)
										.component(Grabbable::new(move |s: &mut Self, pose| {
											s.rows[i].target = pose
										}))
										.component(Derezzable::new(|_| {}))
										.component(crate::components::Lines::new(
											shape(target)
												.into_iter()
												.map(|l| l.color(color).thickness(0.005)),
										))
										.build(),
								)
						}),
				)
		}
	}
	client::run::<TestState>(&[]).await.unwrap()
}
